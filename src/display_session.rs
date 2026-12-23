//! 虚拟屏扩展模式会话编排与异常恢复模块：
//! - 进入锁屏时：保存原显示拓扑与普通顶层窗口位置并原子落盘至 `%LOCALAPPDATA%\VeilLock\display_recovery.txt`；
//!   确保 `MttVDD` 虚拟屏在线，通过 `SetDisplayConfig` 将虚拟屏设为 `(0, 0)` 主显示器、原物理屏保持点亮作为副屏；
//!   隐藏所有副屏任务栏 `Shell_SecondaryTrayWnd`；将普通可见业务窗口迁至虚拟主屏工作区；
//!   并通过 `ClipCursor` 将鼠标光标限制在虚拟主屏范围内（物理屏仅画 VeilLock 待机时钟与密码 UI，零系统弹层泄露）。
//! - 解锁/退出/启动自检/卸载（`--restore-display`）时：解除 `ClipCursor`、恢复 `Shell_SecondaryTrayWnd`、
//!   按快照还原原显示拓扑与业务窗口位置，并清理恢复文件。

use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Devices::Display::{
    DISPLAYCONFIG_ADAPTER_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_PIXELFORMAT_32BPP, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    DisplayConfigSetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS,
    QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY, SDC_SAVE_TO_DATABASE,
    SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HWND, LPARAM, POINT, POINTL,
    RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW,
    MonitorFromWindow,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD,
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ANIMATIONINFO, BeginDeferWindowPos, BringWindowToTop, ClipCursor, DeferWindowPos,
    EndDeferWindowPos, EnumWindows, FindWindowExW, FindWindowW, GW_OWNER, GWL_EXSTYLE,
    GetClassNameW, GetClipCursor, GetCursorPos, GetForegroundWindow, GetWindow, GetWindowLongPtrW,
    GetWindowPlacement, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, IsZoomed, MONITORINFOF_PRIMARY, SPI_GETCLIENTAREAANIMATION,
    SPI_GETFOREGROUNDLOCKTIMEOUT, SPI_SETANIMATION, SPI_SETCLIENTAREAANIMATION,
    SPI_SETFOREGROUNDLOCKTIMEOUT, SW_HIDE, SW_SHOW, SW_SHOWMAXIMIZED, SW_SHOWNOACTIVATE,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSENDCHANGING, SWP_NOSIZE, SWP_NOZORDER,
    SendNotifyMessageW, SetCursorPos, SetForegroundWindow, SetWindowPlacement, SetWindowPos,
    ShowWindow, SystemParametersInfoW, WINDOWPLACEMENT, WM_SETTINGCHANGE, WPF_ASYNCWINDOWPLACEMENT,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};

use crate::crypto::{bytes_to_hex, hex_to_bytes};
use crate::virtual_display::{
    ensure_vdd_online, instance_id_matches_adapter_path, list_mtt_vdd_instance_ids,
    query_mtt_vdd_status, request_vdd_single_display,
};
use crate::win_util::to_wide;

const RECOVERY_MAGIC: &str = "VEILLOCK_DISPLAY_RECOVERY_V1";
const RECOVERY_FILE_NAME: &str = "display_recovery.txt";
const DISPLAYCONFIG_PATH_ACTIVE: u32 = 0x0000_0001;
const DISPLAYCONFIG_PATH_MODE_IDX_INVALID: u32 = 0xFFFF_FFFF;
const DISPLAYCONFIG_ROTATION_ROTATE90: i32 = 2;
const DISPLAYCONFIG_ROTATION_ROTATE270: i32 = 4;

const DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE: i32 = -3;
const DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE: i32 = -4;
const DPI_SCALE_VALS: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

const DWM_REG_SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\Dwm";
const DWM_FORCE_DISABLE_MODE_ANIM: &str = "ForceDisableModeChangeAnimation";
const DWM_STATE_SUBKEY: &str = r"Software\VeilLock\DwmPolicyState";
const DWM_STATE_APPLIED: &str = "Applied";
const DWM_STATE_PREV_EXISTED: &str = "PrevExisted";
const DWM_STATE_PREV_VALUE: &str = "PrevValue";

/// 记录当前进程是否临时关闭了 `SPI_SETCLIENTAREAANIMATION`（消除 Win11 切屏缩放与任务栏图标弹跳，同时保留 DWM 切屏保留帧以避免黑屏）。
static CLIENT_ANIM_RESTORE_PENDING: AtomicBool = AtomicBool::new(false);
static MIN_ANIM_RESTORE_PENDING: AtomicBool = AtomicBool::new(false);
static ANIM_SUPPRESS_GEN: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
struct ParkedVddState {
    device_name: String,
    rect: RECT,
    managed_by_us: bool,
}

static WARM_VDD_STATE: OnceLock<Mutex<Option<ParkedVddState>>> = OnceLock::new();

fn warm_vdd_state() -> &'static Mutex<Option<ParkedVddState>> {
    WARM_VDD_STATE.get_or_init(|| Mutex::new(None))
}

fn is_warm_vdd_managed_by_us() -> bool {
    warm_vdd_state()
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|s| s.managed_by_us))
        .unwrap_or(false)
}

/// 返回当前是否由 VeilLock 维护着未锁屏热备停靠态虚拟屏（用于驱动宿主轻量防越界定时器）。
pub fn is_warm_vdd_guard_needed() -> bool {
    is_warm_vdd_managed_by_us()
}

fn set_warm_vdd_state(next: Option<ParkedVddState>) {
    if let Ok(mut guard) = warm_vdd_state().lock() {
        *guard = next;
    }
}

#[repr(C)]
struct DisplayConfigSourceDpiScaleGet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    min_scale_rel: i32,
    cur_scale_rel: i32,
    max_scale_rel: i32,
}

#[repr(C)]
struct DisplayConfigSourceDpiScaleSet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    scale_rel: i32,
}

fn get_client_area_animation() -> Option<bool> {
    let mut enabled: i32 = 0;
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&mut enabled as *mut i32).cast(),
            0,
        )
    };
    if ok != 0 { Some(enabled != 0) } else { None }
}

#[allow(clippy::manual_dangling_ptr)]
fn set_client_area_animation_in_memory(enabled: bool) -> bool {
    let pv: *mut c_void = if enabled {
        1usize as *mut c_void
    } else {
        null_mut()
    };
    unsafe { SystemParametersInfoW(SPI_SETCLIENTAREAANIMATION, 0, pv, 0) != 0 }
}

fn set_min_animate_in_memory(enabled: bool) -> bool {
    let mut ai = ANIMATIONINFO {
        cbSize: size_of::<ANIMATIONINFO>() as u32,
        iMinAnimate: if enabled { 1 } else { 0 },
    };
    unsafe {
        SystemParametersInfoW(
            SPI_SETANIMATION,
            size_of::<ANIMATIONINFO>() as u32,
            (&mut ai as *mut ANIMATIONINFO).cast(),
            0,
        ) != 0
    }
}

/// 向 `Shell_TrayWnd` 与各 `Shell_SecondaryTrayWnd` 发送非阻塞 `WM_SETTINGCHANGE`，
/// 使 `explorer.exe` 内 `Taskbar.View.dll`（`UISettings.AnimationsEnabled`）立即刷新动画状态，消除切屏后任务栏图标集体跳动。
fn notify_shell_taskbars_animation_change() {
    let primary_cls = to_wide("Shell_TrayWnd");
    let primary_tray = unsafe { FindWindowW(primary_cls.as_ptr(), null()) };
    if !primary_tray.is_null() {
        unsafe {
            let _ = SendNotifyMessageW(
                primary_tray,
                WM_SETTINGCHANGE,
                SPI_SETCLIENTAREAANIMATION as WPARAM,
                0,
            );
        }
    }
    let sec_cls = to_wide("Shell_SecondaryTrayWnd");
    let mut cur = null_mut();
    loop {
        cur = unsafe { FindWindowExW(null_mut(), cur, sec_cls.as_ptr(), null()) };
        if cur.is_null() {
            break;
        }
        unsafe {
            let _ = SendNotifyMessageW(
                cur,
                WM_SETTINGCHANGE,
                SPI_SETCLIENTAREAANIMATION as WPARAM,
                0,
            );
        }
    }
}

/// 切屏前仅抑制 `SPI_SETCLIENTAREAANIMATION`（严禁在 `SetDisplayConfig` 前将 `iMinAnimate` 置 `0`，
/// 否则 Win11 `uDWM.dll` 会放弃切屏保留帧而直接黑屏 2~3s）。若旧版崩溃恢复文件中遗留了 `restore_min_animate`，登记待还原。
fn suppress_animations_for_topology_switch(
    force_client: bool,
    legacy_restore_min: bool,
    reason: &str,
) -> (bool, bool) {
    ANIM_SUPPRESS_GEN.fetch_add(1, Ordering::AcqRel);
    let need_client = force_client
        || CLIENT_ANIM_RESTORE_PENDING.load(Ordering::Acquire)
        || get_client_area_animation() == Some(true);
    if legacy_restore_min {
        MIN_ANIM_RESTORE_PENDING.store(true, Ordering::Release);
    }
    let need_min = MIN_ANIM_RESTORE_PENDING.load(Ordering::Acquire);

    if need_client {
        CLIENT_ANIM_RESTORE_PENDING.store(true, Ordering::Release);
        let ok = set_client_area_animation_in_memory(false);
        crate::diag::log(&format!("anim suppress client_area({reason}) ok={ok}"));
        if ok {
            notify_shell_taskbars_animation_change();
        }
    }
    (need_client, need_min)
}

fn restore_animations_now(reason: &str) {
    let mut changed = false;
    if CLIENT_ANIM_RESTORE_PENDING.swap(false, Ordering::AcqRel) {
        let ok = set_client_area_animation_in_memory(true);
        changed |= ok;
        crate::diag::log(&format!("anim restore client_area({reason}) ok={ok}"));
    }
    if MIN_ANIM_RESTORE_PENDING.swap(false, Ordering::AcqRel) {
        let ok = set_min_animate_in_memory(true);
        changed |= ok;
        crate::diag::log(&format!(
            "anim restore legacy_min_animate({reason}) ok={ok}"
        ));
    }
    if changed {
        notify_shell_taskbars_animation_change();
    }
}

fn schedule_animations_restore_async(delay_ms: u64, reason: &'static str) {
    let expected_gen = ANIM_SUPPRESS_GEN.load(Ordering::Acquire);
    let _ = std::thread::Builder::new()
        .name("veillock-anim-restore".to_string())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(delay_ms));
            if ANIM_SUPPRESS_GEN.load(Ordering::Acquire) == expected_gen
                && (CLIENT_ANIM_RESTORE_PENDING.load(Ordering::Acquire)
                    || MIN_ANIM_RESTORE_PENDING.load(Ordering::Acquire))
            {
                restore_animations_now(reason);
            }
        });
}

/// 进程退出前同步兜底恢复全部动画开关，防止解锁后延迟窗口内立即退出导致系统动画未还原。
pub fn flush_pending_client_animation_restore() {
    ANIM_SUPPRESS_GEN.fetch_add(1, Ordering::AcqRel);
    restore_animations_now("shutdown_flush");
}

fn read_reg_dword(root: HKEY, subkey: &str, name: &str) -> Result<Option<u32>, u32> {
    let subkey_w = to_wide(subkey);
    let name_w = to_wide(name);
    let mut hkey: HKEY = null_mut();
    let open_rc = unsafe { RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_QUERY_VALUE, &mut hkey) };
    if open_rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if open_rc != ERROR_SUCCESS {
        return Err(open_rc);
    }
    let mut value_type: u32 = 0;
    let mut data: u32 = 0;
    let mut size: u32 = size_of::<u32>() as u32;
    let q_rc = unsafe {
        RegQueryValueExW(
            hkey,
            name_w.as_ptr(),
            null(),
            &mut value_type,
            (&mut data as *mut u32).cast(),
            &mut size,
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if q_rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if q_rc != ERROR_SUCCESS {
        return Err(q_rc);
    }
    if value_type != REG_DWORD || size != size_of::<u32>() as u32 {
        return Ok(None);
    }
    Ok(Some(data))
}

fn write_reg_dword(root: HKEY, subkey: &str, name: &str, value: u32) -> Result<(), u32> {
    let subkey_w = to_wide(subkey);
    let name_w = to_wide(name);
    let mut hkey: HKEY = null_mut();
    let c_rc = unsafe {
        RegCreateKeyExW(
            root,
            subkey_w.as_ptr(),
            0,
            null(),
            0,
            KEY_SET_VALUE,
            null(),
            &mut hkey,
            null_mut(),
        )
    };
    if c_rc != ERROR_SUCCESS {
        return Err(c_rc);
    }
    let s_rc = unsafe {
        RegSetValueExW(
            hkey,
            name_w.as_ptr(),
            0,
            REG_DWORD,
            (&value as *const u32).cast(),
            size_of::<u32>() as u32,
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if s_rc != ERROR_SUCCESS {
        return Err(s_rc);
    }
    Ok(())
}

fn delete_reg_value(root: HKEY, subkey: &str, name: &str) -> Result<(), u32> {
    let subkey_w = to_wide(subkey);
    let name_w = to_wide(name);
    let mut hkey: HKEY = null_mut();
    let o_rc = unsafe { RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_SET_VALUE, &mut hkey) };
    if o_rc == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    if o_rc != ERROR_SUCCESS {
        return Err(o_rc);
    }
    let d_rc = unsafe { RegDeleteValueW(hkey, name_w.as_ptr()) };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if d_rc != ERROR_SUCCESS && d_rc != ERROR_FILE_NOT_FOUND {
        return Err(d_rc);
    }
    Ok(())
}

/// 清理旧版本写入的 `HKLM\SOFTWARE\Microsoft\Windows\Dwm\ForceDisableModeChangeAnimation`：
/// 实测在 Win11 26300 上将该键置 `1` 会强制 `uDWM.dll` 丢弃切屏保留帧并在切屏期间输出 2~3s 纯黑帧；
/// 因此无论 `HKCU` 备份标记是否存在（含跨管理员/安装器会话场景），只要检测到该键被置为非 0，均精确还原或删除。
pub fn cleanup_legacy_dwm_mode_change_policy() {
    let applied = read_reg_dword(HKEY_CURRENT_USER, DWM_STATE_SUBKEY, DWM_STATE_APPLIED)
        .ok()
        .flatten()
        == Some(1);
    let existed = applied
        && read_reg_dword(HKEY_CURRENT_USER, DWM_STATE_SUBKEY, DWM_STATE_PREV_EXISTED)
            .ok()
            .flatten()
            == Some(1);
    let cur_hklm = read_reg_dword(
        HKEY_LOCAL_MACHINE,
        DWM_REG_SUBKEY,
        DWM_FORCE_DISABLE_MODE_ANIM,
    )
    .ok()
    .flatten();
    if !applied && cur_hklm.unwrap_or(0) == 0 {
        return;
    }
    let res = if existed {
        let val = read_reg_dword(HKEY_CURRENT_USER, DWM_STATE_SUBKEY, DWM_STATE_PREV_VALUE)
            .ok()
            .flatten()
            .unwrap_or(0);
        write_reg_dword(
            HKEY_LOCAL_MACHINE,
            DWM_REG_SUBKEY,
            DWM_FORCE_DISABLE_MODE_ANIM,
            val,
        )
    } else {
        delete_reg_value(
            HKEY_LOCAL_MACHINE,
            DWM_REG_SUBKEY,
            DWM_FORCE_DISABLE_MODE_ANIM,
        )
    };
    if res.is_ok() {
        let _ = delete_reg_value(HKEY_CURRENT_USER, DWM_STATE_SUBKEY, DWM_STATE_APPLIED);
        let _ = delete_reg_value(HKEY_CURRENT_USER, DWM_STATE_SUBKEY, DWM_STATE_PREV_EXISTED);
        let _ = delete_reg_value(HKEY_CURRENT_USER, DWM_STATE_SUBKEY, DWM_STATE_PREV_VALUE);
        crate::diag::log(&format!(
            "dwm ForceDisableModeChangeAnimation cleaned prev_hklm={cur_hklm:?} applied={applied}"
        ));
    }
}

/// `DISPLAYCONFIG_SOURCE_MODE` 保存旋转前分辨率；若目标旋转 90°/270°（竖屏），需交换宽高才能得到真实桌面占位。
pub fn rotated_monitor_size(width: u32, height: u32, rotation: i32) -> (i32, i32) {
    let w = width.max(1) as i32;
    let h = height.max(1) as i32;
    if rotation == DISPLAYCONFIG_ROTATION_ROTATE90 || rotation == DISPLAYCONFIG_ROTATION_ROTATE270 {
        (h, w)
    } else {
        (w, h)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SavedWindowEntry {
    pub hwnd: isize,
    pub pid: u32,
    pub show_cmd: u32,
    pub flags: u32,
    pub normal_rect: [i32; 4],
    pub current_rect: [i32; 4],
}

#[derive(Clone)]
struct DisplayRecoveryData {
    paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: Vec<DISPLAYCONFIG_MODE_INFO>,
    windows: Vec<SavedWindowEntry>,
    primary_device: Option<String>,
    disconnect_vdd_on_restore: bool,
    restore_client_animation: bool,
    restore_min_animate: bool,
    foreground_hwnd: isize,
    foreground_pid: u32,
}

fn rect_to_arr(rc: RECT) -> [i32; 4] {
    [rc.left, rc.top, rc.right, rc.bottom]
}

fn arr_to_rect(arr: [i32; 4]) -> RECT {
    RECT {
        left: arr[0],
        top: arr[1],
        right: arr[2],
        bottom: arr[3],
    }
}

fn rect_eq(a: RECT, b: RECT) -> bool {
    a.left == b.left && a.top == b.top && a.right == b.right && a.bottom == b.bottom
}

fn rect_eq_tol(a: RECT, b: RECT, tol: i32) -> bool {
    (a.left - b.left).abs() <= tol
        && (a.top - b.top).abs() <= tol
        && (a.right - b.right).abs() <= tol
        && (a.bottom - b.bottom).abs() <= tol
}

/// 屏幕拓扑规划的纯数据输入，便于无硬件依赖的单元测试验证。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MonitorRectPlan {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

fn rects_overlap_i32(a: RECT, b: RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

/// 根据虚拟主屏与物理副屏当前矩形生成互不重叠的扩展屏坐标：
/// - 虚拟屏永远置于 `(0, 0)`（Windows 主显示器）；
/// - 与虚拟主屏（及已保留物理屏）不重叠的物理屏保持原 `(x, y)` 不动，避免副屏无谓大幅跳移；
/// - 重叠的物理屏按顺序向右平铺到首个无重叠位置。
pub fn compute_extended_positions(
    virtual_size: (i32, i32),
    physical_rects: &[MonitorRectPlan],
) -> (POINTL, Vec<POINTL>) {
    let virt_w = virtual_size.0.max(1);
    let virt_h = virtual_size.1.max(1);
    let virt_rect = RECT {
        left: 0,
        top: 0,
        right: virt_w,
        bottom: virt_h,
    };

    let mut placed: Vec<RECT> = vec![virt_rect];
    let mut positions: Vec<Option<POINTL>> = vec![None; physical_rects.len()];

    // 第一轮：优先保留原本与虚拟主屏及已占位区域无重叠的物理屏位置（如左侧竖屏）
    for (idx, phys) in physical_rects.iter().enumerate() {
        let w = phys.width.max(1);
        let h = phys.height.max(1);
        let orig = RECT {
            left: phys.x,
            top: phys.y,
            right: phys.x.saturating_add(w),
            bottom: phys.y.saturating_add(h),
        };
        if !placed.iter().any(|&r| rects_overlap_i32(orig, r)) {
            placed.push(orig);
            positions[idx] = Some(POINTL {
                x: phys.x,
                y: phys.y,
            });
        }
    }

    // 第二轮：将重叠的物理屏平铺至右侧首个互不重叠的位置
    for (idx, phys) in physical_rects.iter().enumerate() {
        if positions[idx].is_some() {
            continue;
        }
        let w = phys.width.max(1);
        let h = phys.height.max(1);
        let mut x = virt_w;
        loop {
            let cand = RECT {
                left: x,
                top: 0,
                right: x.saturating_add(w),
                bottom: h,
            };
            if let Some(hit) = placed.iter().find(|&&r| rects_overlap_i32(cand, r)) {
                x = hit.right.max(x.saturating_add(1));
            } else {
                placed.push(cand);
                positions[idx] = Some(POINTL { x, y: 0 });
                break;
            }
        }
    }

    let resolved = positions
        .into_iter()
        .map(|p| p.unwrap_or(POINTL { x: virt_w, y: 0 }))
        .collect();
    (POINTL { x: 0, y: 0 }, resolved)
}

/// 计算未锁屏热备驻留时虚拟屏的 1 像素单点邻接停靠坐标：
/// - 选取最左侧物理显示器（`min_x`，并列取 `min_y`）为锚点；
/// - 将虚拟屏停靠在锚点左上外侧 `(anchor.x - virt_w, anchor.y - virt_h + 1)`：
///   1) 因 `x + virt_w == anchor.x <= 所有物理屏.left`，数学上保证与任意多屏拓扑 100% 零重叠；
///   2) 仅在 `(anchor.x, anchor.y)` 共享 1 像素边缘，满足 Windows 多屏邻接校验且不触发系统自动吸附；
///   3) 完整保留主屏右上角 `[X]` 关闭按钮、右下角系统托盘/显示桌面角落与左下角开始按钮的实体边界。
pub fn compute_parked_virtual_position(
    virtual_size: (i32, i32),
    physical_rects: &[MonitorRectPlan],
) -> POINTL {
    let virt_w = virtual_size.0.max(1);
    let virt_h = virtual_size.1.max(1);
    let Some(anchor) = physical_rects.iter().min_by_key(|p| (p.x, p.y)) else {
        return POINTL {
            x: -virt_w,
            y: -virt_h + 1,
        };
    };
    POINTL {
        x: anchor.x.saturating_sub(virt_w),
        y: anchor.y.saturating_sub(virt_h).saturating_add(1),
    }
}

/// 将源工作区中的窗口矩形平移/必要时缩放限制到目标工作区内，保持可见且尽量维持原尺寸。
pub fn compute_migrated_rect(src: RECT, src_work: RECT, dst_work: RECT) -> RECT {
    let dst_w = (dst_work.right - dst_work.left).max(1);
    let dst_h = (dst_work.bottom - dst_work.top).max(1);
    let src_w = (src.right - src.left).max(1).min(dst_w);
    let src_h = (src.bottom - src.top).max(1).min(dst_h);
    let rel_x = (src.left - src_work.left).max(0);
    let rel_y = (src.top - src_work.top).max(0);
    let max_left = (dst_work.right - src_w).max(dst_work.left);
    let max_top = (dst_work.bottom - src_h).max(dst_work.top);
    let left = (dst_work.left + rel_x).clamp(dst_work.left, max_left);
    let top = (dst_work.top + rel_y).clamp(dst_work.top, max_top);
    RECT {
        left,
        top,
        right: left + src_w,
        bottom: top + src_h,
    }
}

/// 判断窗口矩形的中心点是否落在目标矩形内（用于判断是否已在目标屏、避免无效重排）。
pub fn rect_center_in_rect(win: RECT, container: RECT) -> bool {
    let cx = (win.left as i64 + win.right as i64) / 2;
    let cy = (win.top as i64 + win.bottom as i64) / 2;
    cx >= container.left as i64
        && cx < container.right as i64
        && cy >= container.top as i64
        && cy < container.bottom as i64
}

/// 判断窗口中心是否落在任意活动显示器内（用于解锁兜底拉回离屏/幽灵屏窗口）。
pub fn is_window_center_on_any_monitor(win: RECT, monitors: &[RECT]) -> bool {
    monitors.iter().any(|&mon| rect_center_in_rect(win, mon))
}

/// 将任意窗口矩形直接钳制进目标工作区内（仅在越界或超出尺寸时平移/收束，避免误减工作区原点）。
pub fn clamp_rect_into_work_area(src: RECT, dst_work: RECT) -> RECT {
    let dst_w = (dst_work.right - dst_work.left).max(1);
    let dst_h = (dst_work.bottom - dst_work.top).max(1);
    let src_w = (src.right - src.left).max(1).min(dst_w);
    let src_h = (src.bottom - src.top).max(1).min(dst_h);
    let max_left = (dst_work.right - src_w).max(dst_work.left);
    let max_top = (dst_work.bottom - src_h).max(dst_work.top);
    let left = src.left.clamp(dst_work.left, max_left);
    let top = src.top.clamp(dst_work.top, max_top);
    RECT {
        left,
        top,
        right: left + src_w,
        bottom: top + src_h,
    }
}

/// 判断某个顶层窗口是否属于应当在虚拟屏锁屏期间迁移至虚拟主屏的普通应用窗口。
#[allow(clippy::too_many_arguments)]
pub fn should_migrate_window(
    visible: bool,
    minimized: bool,
    cloaked: bool,
    has_owner: bool,
    is_tool_or_overlay: bool,
    same_pid: bool,
    class_name: &str,
    width: i32,
    height: i32,
) -> bool {
    if !visible || minimized || cloaked || has_owner || is_tool_or_overlay || same_pid {
        return false;
    }
    if width <= 4 || height <= 4 {
        return false;
    }
    // 注意：保留可见且非 cloaked 的 ApplicationFrameWindow（系统设置、商店、照片等 UWP 应用窗口）
    !matches!(
        class_name,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Windows.UI.Core.CoreWindow"
            | "ControlCenterWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "XamlExplorerHostIslandWindow"
            | "MultitaskingViewFrame"
    )
}

/// 校验恢复目标窗口句柄是否仍归属原进程（防止窗口销毁后 HWND 被系统复用导致误移动）。
pub fn is_safe_window_restore_target(still_valid: bool, current_pid: u32, saved_pid: u32) -> bool {
    still_valid && saved_pid != 0 && current_pid == saved_pid
}

pub fn default_recovery_path() -> Result<PathBuf, String> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| "环境变量 LOCALAPPDATA 不可用".to_string())?;
    Ok(PathBuf::from(local_app_data)
        .join("VeilLock")
        .join(RECOVERY_FILE_NAME))
}

fn serialize_recovery_data(data: &DisplayRecoveryData) -> String {
    let path_size = size_of::<DISPLAYCONFIG_PATH_INFO>();
    let mode_size = size_of::<DISPLAYCONFIG_MODE_INFO>();
    let paths_bytes = unsafe {
        std::slice::from_raw_parts(
            data.paths.as_ptr().cast::<u8>(),
            data.paths.len() * path_size,
        )
    };
    let modes_bytes = unsafe {
        std::slice::from_raw_parts(
            data.modes.as_ptr().cast::<u8>(),
            data.modes.len() * mode_size,
        )
    };
    let mut out = format!(
        "{RECOVERY_MAGIC}\npath_size={path_size}\nmode_size={mode_size}\nprimary_device={}\ndisconnect_vdd_on_restore={}\nrestore_client_animation={}\nrestore_min_animate={}\nforeground_hwnd={}\nforeground_pid={}\npaths_hex={}\nmodes_hex={}\n",
        data.primary_device.as_deref().unwrap_or(""),
        if data.disconnect_vdd_on_restore {
            "true"
        } else {
            "false"
        },
        if data.restore_client_animation {
            "true"
        } else {
            "false"
        },
        if data.restore_min_animate {
            "true"
        } else {
            "false"
        },
        data.foreground_hwnd,
        data.foreground_pid,
        bytes_to_hex(paths_bytes),
        bytes_to_hex(modes_bytes),
    );
    for w in &data.windows {
        out.push_str(&format!(
            "win={},{},{},{},{},{},{},{},{},{},{},{}\n",
            w.hwnd,
            w.pid,
            w.show_cmd,
            w.flags,
            w.normal_rect[0],
            w.normal_rect[1],
            w.normal_rect[2],
            w.normal_rect[3],
            w.current_rect[0],
            w.current_rect[1],
            w.current_rect[2],
            w.current_rect[3],
        ));
    }
    out
}

fn parse_recovery_data(content: &str) -> Result<DisplayRecoveryData, String> {
    let mut lines = content.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines.next() != Some(RECOVERY_MAGIC) {
        return Err("显示恢复文件头标识不匹配".to_string());
    }
    let expected_path_size = size_of::<DISPLAYCONFIG_PATH_INFO>();
    let expected_mode_size = size_of::<DISPLAYCONFIG_MODE_INFO>();
    let mut path_size = 0usize;
    let mut mode_size = 0usize;
    let mut primary_device: Option<String> = None;
    let mut disconnect_vdd_on_restore = true;
    let mut restore_client_animation = false;
    let mut restore_min_animate = false;
    let mut foreground_hwnd: isize = 0;
    let mut foreground_pid: u32 = 0;
    let mut paths_bytes: Option<Vec<u8>> = None;
    let mut modes_bytes: Option<Vec<u8>> = None;
    let mut windows = Vec::new();

    for line in lines {
        let Some((key, value)) = line.split_once('=') else {
            return Err("显示恢复文件行格式无效".to_string());
        };
        match key {
            "path_size" => {
                path_size = value
                    .parse::<usize>()
                    .map_err(|_| "path_size 解析失败".to_string())?;
            }
            "mode_size" => {
                mode_size = value
                    .parse::<usize>()
                    .map_err(|_| "mode_size 解析失败".to_string())?;
            }
            "primary_device" => {
                let trimmed = value.trim();
                primary_device = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
            }
            "disconnect_vdd_on_restore" => {
                disconnect_vdd_on_restore = !matches!(value, "false" | "0");
            }
            "restore_client_animation" => {
                restore_client_animation = matches!(value, "true" | "1");
            }
            "restore_min_animate" => {
                restore_min_animate = matches!(value, "true" | "1");
            }
            "foreground_hwnd" => {
                foreground_hwnd = value.parse::<isize>().unwrap_or(0);
            }
            "foreground_pid" => {
                foreground_pid = value.parse::<u32>().unwrap_or(0);
            }
            "paths_hex" => {
                paths_bytes = Some(hex_to_bytes(value)?);
            }
            "modes_hex" => {
                modes_bytes = Some(hex_to_bytes(value)?);
            }
            "win" => {
                let parts: Vec<&str> = value.split(',').collect();
                if parts.len() != 12 {
                    return Err("窗口恢复条目字段数量无效".to_string());
                }
                let p = |idx: usize| -> Result<i32, String> {
                    parts[idx]
                        .parse::<i32>()
                        .map_err(|_| "窗口恢复坐标字段无效".to_string())
                };
                windows.push(SavedWindowEntry {
                    hwnd: parts[0]
                        .parse::<isize>()
                        .map_err(|_| "窗口句柄解析失败".to_string())?,
                    pid: parts[1]
                        .parse::<u32>()
                        .map_err(|_| "窗口 PID 解析失败".to_string())?,
                    show_cmd: parts[2]
                        .parse::<u32>()
                        .map_err(|_| "窗口 showCmd 解析失败".to_string())?,
                    flags: parts[3]
                        .parse::<u32>()
                        .map_err(|_| "窗口 flags 解析失败".to_string())?,
                    normal_rect: [p(4)?, p(5)?, p(6)?, p(7)?],
                    current_rect: [p(8)?, p(9)?, p(10)?, p(11)?],
                });
            }
            _ => {}
        }
    }

    if path_size != expected_path_size || mode_size != expected_mode_size {
        return Err("显示恢复文件与当前系统结构体大小不匹配".to_string());
    }
    let pb = paths_bytes.ok_or_else(|| "显示恢复文件缺少 paths_hex".to_string())?;
    let mb = modes_bytes.ok_or_else(|| "显示恢复文件缺少 modes_hex".to_string())?;
    if !pb.len().is_multiple_of(path_size) || !mb.len().is_multiple_of(mode_size) {
        return Err("显示恢复文件字节长度未对齐".to_string());
    }
    let path_count = pb.len() / path_size;
    let mode_count = mb.len() / mode_size;
    if path_count == 0 {
        return Err("显示恢复文件不包含任何活动显示路径".to_string());
    }

    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = unsafe { vec![std::mem::zeroed(); path_count] };
    unsafe {
        std::ptr::copy_nonoverlapping(pb.as_ptr(), paths.as_mut_ptr().cast::<u8>(), pb.len());
    }
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = unsafe { vec![std::mem::zeroed(); mode_count] };
    if !mb.is_empty() {
        unsafe {
            std::ptr::copy_nonoverlapping(mb.as_ptr(), modes.as_mut_ptr().cast::<u8>(), mb.len());
        }
    }

    Ok(DisplayRecoveryData {
        paths,
        modes,
        windows,
        primary_device,
        disconnect_vdd_on_restore,
        restore_client_animation,
        restore_min_animate,
        foreground_hwnd,
        foreground_pid,
    })
}

fn save_recovery_data(path: &Path, data: &DisplayRecoveryData) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建恢复文件目录失败：{e}"))?;
    }
    let tmp = path.with_extension("txt.tmp");
    fs::write(&tmp, serialize_recovery_data(data))
        .map_err(|e| format!("写入显示恢复临时文件失败：{e}"))?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("保存显示恢复文件失败：{err}"));
    }
    Ok(())
}

/// 活动虚拟屏扩展会话句柄（`Drop` 时自动兜底恢复，确保不会滞留异常拓扑或光标围栏）。
pub struct VirtualDisplaySession {
    recovery_path: PathBuf,
    recovery: DisplayRecoveryData,
    pub virtual_device_name: String,
    pub preferred_clock_device: Option<String>,
    pub virtual_rect: RECT,
    virtual_work: RECT,
    vdd_instances: Vec<String>,
    hidden_secondary_taskbars: Vec<isize>,
    active: bool,
}

impl VirtualDisplaySession {
    #[allow(dead_code)]
    pub fn enter() -> Result<Self, String> {
        Self::enter_with_notify(None, |_, _| {})
    }

    /// 启动虚拟屏扩展模式，并在 `SetDisplayConfig` 切屏完成瞬间通过 `on_topology_applied` 立即通知遮罩平移到位：
    /// 1. 记录原物理多屏拓扑、前台焦点窗口、系统客户端动画状态与业务窗口 Z 序栈并原子落盘；
    /// 2. 优先走 `3 -> 3` 热备原地 `sourceMode.position` 坐标级切换（零跨显卡挂载/卸载、零 2~3s 黑屏、零 1~2s 冻结）；
    ///    若虚拟屏尚未热备，则自动走一次挂载并标记纳入热备池，后续解锁与再次锁屏全程走 `3 -> 3`；
    /// 3. 切屏前仅关闭 `SPI_SETCLIENTAREAANIMATION`（保留 DWM 切屏保留帧以避免黑屏，锁屏全程保持关闭杜绝收缩动画）；
    /// 4. 切换为“虚拟主屏 `(0,0)` + 物理副屏平铺”，对齐虚拟屏 DPI 档位并立即回调平移遮罩；
    /// 5. 隐藏全部 `Shell_SecondaryTrayWnd` 并限制鼠标光标在虚拟主屏范围内。
    pub fn enter_with_notify<F>(
        pre_lock_foreground: Option<(isize, u32)>,
        mut on_topology_applied: F,
    ) -> Result<Self, String>
    where
        F: FnMut(&str, Option<&str>),
    {
        let te = Instant::now();
        crate::diag::log("vdd_session::enter START");
        cleanup_legacy_dwm_mode_change_policy();
        let recovery_path = default_recovery_path()?;
        let (orig_paths, orig_modes) = query_display_config(QDC_ONLY_ACTIVE_PATHS)?;
        if orig_paths.is_empty() {
            return Err("未检测到任何活动显示器".to_string());
        }

        let mtt_instances = list_mtt_vdd_instance_ids();
        let primary_info = find_primary_physical_info(&orig_paths, &orig_modes, &mtt_instances);
        let orig_primary_device = primary_info.as_ref().and_then(|i| i.device_name.clone());
        let orig_primary_size = primary_info
            .as_ref()
            .map(|i| i.size)
            .unwrap_or((1920, 1080));
        let orig_primary_dpi_pct = primary_info.as_ref().and_then(|i| i.dpi_percent);
        let windows = snapshot_migratable_windows();
        let (foreground_hwnd, foreground_pid) = pre_lock_foreground
            .or_else(|| windows.first().map(|w| (w.hwnd, w.pid)))
            .unwrap_or((0, 0));
        let warm_managed = is_warm_vdd_managed_by_us();
        let orig_vdd_rects: Vec<RECT> = orig_paths
            .iter()
            .filter(|p| is_path_mtt_vdd(p, &mtt_instances))
            .filter_map(query_source_device_name)
            .filter_map(|dev| query_monitor_bounds(&dev).map(|(rc, _, _)| rc))
            .collect();
        let had_windows_on_vdd = !warm_managed
            && !orig_vdd_rects.is_empty()
            && windows.iter().any(|w| {
                is_window_center_on_any_monitor(arr_to_rect(w.current_rect), &orig_vdd_rects)
            });
        let user_had_client_anim = CLIENT_ANIM_RESTORE_PENDING.load(Ordering::Acquire)
            || get_client_area_animation() == Some(true);
        let recovery = DisplayRecoveryData {
            paths: orig_paths.clone(),
            modes: orig_modes.clone(),
            windows,
            primary_device: orig_primary_device.clone(),
            disconnect_vdd_on_restore: warm_managed || !had_windows_on_vdd,
            restore_client_animation: user_had_client_anim,
            restore_min_animate: false,
            foreground_hwnd,
            foreground_pid,
        };
        save_recovery_data(&recovery_path, &recovery)?;

        let result = (|| -> Result<Self, String> {
            let mut vdd_instances = mtt_instances;
            let (sup_client, _) =
                suppress_animations_for_topology_switch(user_had_client_anim, false, "vdd_enter");
            let ta = Instant::now();

            // 优先走 3->3 热备原地坐标切换（零跨显卡挂载、零黑屏、零冻结）
            let mut entered_3to3 = false;
            if !vdd_instances.is_empty()
                && let Some((inplace_paths, inplace_modes)) = try_build_inplace_locked_config(
                    &orig_paths,
                    &orig_modes,
                    &vdd_instances,
                    orig_primary_size,
                )
            {
                match apply_position_only_display_config(&inplace_paths, &inplace_modes) {
                    Ok(()) => {
                        entered_3to3 = true;
                        crate::diag::log(&format!(
                            "vdd_session apply_display_config(enter_3to3) OK ms={} sup_client={sup_client}",
                            ta.elapsed().as_millis()
                        ));
                    }
                    Err(err) => {
                        crate::diag::log(&format!(
                            "vdd_session enter_3to3 fallback to cold: {err}"
                        ));
                    }
                }
            }
            if !entered_3to3 {
                let (all_paths, all_modes, vdd_idx) =
                    resolve_cold_vdd_path(&mut vdd_instances, orig_primary_size)?;
                let (new_paths, new_modes) = build_extended_display_config(
                    &orig_paths,
                    &orig_modes,
                    &all_paths,
                    &all_modes,
                    vdd_idx,
                    &vdd_instances,
                    orig_primary_size,
                )?;
                apply_display_config(&new_paths, &new_modes, false)?;
                crate::diag::log(&format!(
                    "vdd_session apply_display_config(enter_cold) OK orig_paths={} ms={} sup_client={sup_client}",
                    orig_paths.len(),
                    ta.elapsed().as_millis()
                ));
            }

            let (active_vdd_path, virtual_device_name, mut virtual_rect, mut virtual_work) =
                wait_for_virtual_primary(&vdd_instances)?;

            on_topology_applied(&virtual_device_name, orig_primary_device.as_deref());

            if let Some(target_pct) = orig_primary_dpi_pct
                && sync_source_dpi_percent(&active_vdd_path, target_pct)
                && let Some((rc, work, _)) = query_monitor_bounds(&virtual_device_name)
            {
                virtual_rect = rc;
                virtual_work = work;
            }

            let hidden_secondary_taskbars = hide_secondary_taskbars();
            apply_cursor_clip(virtual_rect);
            crate::diag::log(&format!(
                "vdd_session::enter OK virt={} rect=({},{},{}x{}) fg=0x{:X}(pid={}) orig_dpi_pct={:?} hidden_taskbars={} total_ms={}",
                virtual_device_name,
                virtual_rect.left,
                virtual_rect.top,
                virtual_rect.right - virtual_rect.left,
                virtual_rect.bottom - virtual_rect.top,
                foreground_hwnd as usize,
                foreground_pid,
                orig_primary_dpi_pct,
                hidden_secondary_taskbars.len(),
                te.elapsed().as_millis()
            ));

            Ok(Self {
                recovery_path: recovery_path.clone(),
                recovery: recovery.clone(),
                virtual_device_name,
                preferred_clock_device: orig_primary_device,
                virtual_rect,
                virtual_work,
                vdd_instances,
                hidden_secondary_taskbars,
                active: true,
            })
        })();

        if result.is_err() {
            let _ = restore_display_and_windows(&recovery, None, true, false);
            let _ = fs::remove_file(&recovery_path);
        }
        result
    }

    /// 仅迁移中心仍位于物理副屏上的普通业务窗口（已在虚拟主屏上的窗口跳过，避免无意义重排卡顿）。
    pub fn migrate_windows_now(&self) {
        if !self.active {
            return;
        }
        let tm = Instant::now();
        migrate_windows_to_virtual(&self.recovery.windows, self.virtual_rect, self.virtual_work);
        crate::diag::log(&format!(
            "vdd_session migrate_windows_now count={} ms={}",
            self.recovery.windows.len(),
            tm.elapsed().as_millis()
        ));
    }

    /// 轻量 500ms 心跳守护：仅校验鼠标围栏与副屏任务栏，锁屏全程保持系统切屏动画抑制（不在锁屏中途提前恢复）。
    pub fn enforce_cursor_and_taskbars(&mut self) {
        if !self.active {
            return;
        }
        for hwnd in hide_secondary_taskbars() {
            if !self.hidden_secondary_taskbars.contains(&hwnd) {
                self.hidden_secondary_taskbars.push(hwnd);
            }
        }
        ensure_cursor_clip(self.virtual_rect);
    }

    /// 响应 `WM_DISPLAYCHANGE`：复用缓存的 `vdd_instances`（零 SetupAPI 设备树扫描开销）重新校验虚拟屏 GDI 名称与矩形。
    pub fn refresh_after_display_change(&mut self) -> Option<String> {
        if !self.active {
            return None;
        }
        let mut renamed_to = None;
        if !self.vdd_instances.is_empty()
            && let Ok((active_paths, _)) = query_display_config(QDC_ONLY_ACTIVE_PATHS)
            && let Some(idx) = find_mtt_vdd_path_index(&active_paths, &self.vdd_instances)
            && let Some(dev_name) = query_source_device_name(&active_paths[idx])
            && !dev_name.eq_ignore_ascii_case(&self.virtual_device_name)
        {
            self.virtual_device_name = dev_name.clone();
            renamed_to = Some(dev_name);
        }
        if let Some((rc, work, _)) = query_monitor_bounds(&self.virtual_device_name) {
            self.virtual_rect = rc;
            self.virtual_work = work;
        }
        self.enforce_cursor_and_taskbars();
        renamed_to
    }

    /// 正常解锁：将物理主屏切回 `(0, 0)` 并将 `MttVDD` 原地退回 1px 热备停靠位（`3 -> 3` 零断屏、零黑屏）。
    pub fn restore(&mut self, keep_vdd_warm: bool) {
        self.restore_with_mode(false, keep_vdd_warm);
    }

    /// 进程退出时同步恢复原显示拓扑、卸载热备虚拟屏并还原系统动画状态。
    pub fn restore_sync(&mut self) {
        self.restore_with_mode(true, false);
    }

    fn restore_with_mode(&mut self, sync_anim_restore: bool, keep_vdd_warm: bool) {
        if !self.active {
            return;
        }
        self.active = false;
        let hidden = std::mem::take(&mut self.hidden_secondary_taskbars);
        if restore_display_and_windows(
            &self.recovery,
            Some(&hidden),
            sync_anim_restore,
            keep_vdd_warm,
        )
        .is_ok()
        {
            let _ = fs::remove_file(&self.recovery_path);
        }
    }
}

impl Drop for VirtualDisplaySession {
    fn drop(&mut self) {
        self.restore_with_mode(true, false);
    }
}

fn resolve_cold_vdd_path(
    vdd_instances: &mut Vec<String>,
    target_size: (u32, u32),
) -> Result<
    (
        Vec<DISPLAYCONFIG_PATH_INFO>,
        Vec<DISPLAYCONFIG_MODE_INFO>,
        usize,
    ),
    String,
> {
    let mut all = query_display_config(QDC_ALL_PATHS)?;
    let mut idx = if vdd_instances.is_empty() {
        None
    } else {
        find_mtt_vdd_path_index(&all.0, vdd_instances)
    };
    if idx.is_none() {
        ensure_vdd_online(target_size.0, target_size.1)?;
        *vdd_instances = list_mtt_vdd_instance_ids();
        if vdd_instances.is_empty() {
            return Err("未检测到可用的 MttVDD 虚拟显示器设备".to_string());
        }
        all = query_display_config(QDC_ALL_PATHS)?;
        idx = find_mtt_vdd_path_index(&all.0, vdd_instances);
    }
    if idx.is_none() {
        let _ = request_vdd_single_display();
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(250));
            all = query_display_config(QDC_ALL_PATHS)?;
            idx = find_mtt_vdd_path_index(&all.0, vdd_instances);
            if idx.is_some() {
                break;
            }
        }
    }
    let Some(vdd_idx) = idx else {
        return Err("已启用 MttVDD 驱动，但系统未报告可用的虚拟显示器路径".to_string());
    };
    Ok((all.0, all.1, vdd_idx))
}

fn wait_for_virtual_primary(
    vdd_instances: &[String],
) -> Result<(DISPLAYCONFIG_PATH_INFO, String, RECT, RECT), String> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Ok((active_paths, _)) = query_display_config(QDC_ONLY_ACTIVE_PATHS)
            && let Some(idx) = find_mtt_vdd_path_index(&active_paths, vdd_instances)
            && let Some(dev_name) = query_source_device_name(&active_paths[idx])
            && let Some((rc, work, is_primary)) = query_monitor_bounds(&dev_name)
            && is_primary
        {
            return Ok((active_paths[idx], dev_name, rc, work));
        }
        if Instant::now() >= deadline {
            return Err("切换虚拟显示器为主屏超时，已回滚原显示配置".to_string());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// 后台非阻塞预备函数：确认 `MttVDD` 已安装并在需要时唤醒管道枚举路径（不做任何 `SetDisplayConfig` 调用）。
pub fn prepare_vdd_for_warm_park() -> bool {
    if !query_mtt_vdd_status().is_installed() {
        return false;
    }
    let instances = list_mtt_vdd_instance_ids();
    if !instances.is_empty()
        && let Ok((all_paths, _)) = query_display_config(QDC_ALL_PATHS)
        && find_mtt_vdd_path_index(&all_paths, &instances).is_some()
    {
        return true;
    }
    if ensure_vdd_online(1920, 1080).is_err() {
        return false;
    }
    let instances = list_mtt_vdd_instance_ids();
    if instances.is_empty() {
        return false;
    }
    if let Ok((all_paths, _)) = query_display_config(QDC_ALL_PATHS)
        && find_mtt_vdd_path_index(&all_paths, &instances).is_some()
    {
        return true;
    }
    let _ = request_vdd_single_display();
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        if let Ok((all_paths, _)) = query_display_config(QDC_ALL_PATHS)
            && find_mtt_vdd_path_index(&all_paths, &instances).is_some()
        {
            return true;
        }
    }
    false
}

/// 主线程幂等热备挂载：将 `MttVDD` 预先停靠在最左侧物理屏左上外侧 1px 角点（不传 `SDC_SAVE_TO_DATABASE`），
/// 使后续每次锁屏与解锁均为 `3 -> 3` 原地坐标平移，彻底消除跨显卡热插拔引发的 2~3s 黑屏与 1~2s 冻结。
pub fn ensure_vdd_warm_parked() -> Result<bool, String> {
    cleanup_legacy_dwm_mode_change_policy();
    let mut vdd_instances = list_mtt_vdd_instance_ids();
    if vdd_instances.is_empty() {
        set_warm_vdd_state(None);
        return Ok(false);
    }
    let (active_paths, active_modes) = query_display_config(QDC_ONLY_ACTIVE_PATHS)?;
    if active_paths.is_empty() {
        return Ok(false);
    }
    let Some(primary_info) =
        find_primary_physical_info(&active_paths, &active_modes, &vdd_instances)
    else {
        return Ok(false);
    };
    let target_size = (primary_info.size.0.max(800), primary_info.size.1.max(600));
    let phys_plans = collect_physical_plans(&active_paths, &active_modes, &vdd_instances);
    if phys_plans.is_empty() {
        return Ok(false);
    }
    let park_pos =
        compute_parked_virtual_position((target_size.0 as i32, target_size.1 as i32), &phys_plans);

    if let Some(active_idx) = find_mtt_vdd_path_index(&active_paths, &vdd_instances) {
        let already_managed = is_warm_vdd_managed_by_us();
        let dev_name = query_source_device_name(&active_paths[active_idx]).unwrap_or_default();
        let cur_bounds = query_monitor_bounds(&dev_name).map(|(rc, _, _)| rc);
        let has_user_windows = !already_managed
            && cur_bounds.is_some_and(|rc| {
                snapshot_migratable_windows()
                    .iter()
                    .any(|w| rect_center_in_rect(arr_to_rect(w.current_rect), rc))
            });
        if has_user_windows {
            if let Some(rc) = cur_bounds {
                set_warm_vdd_state(Some(ParkedVddState {
                    device_name: dev_name,
                    rect: rc,
                    managed_by_us: false,
                }));
            }
            return Ok(true);
        }
        let src_idx = unsafe { active_paths[active_idx].sourceInfo.Anonymous.modeInfoIdx };
        if src_idx != DISPLAYCONFIG_PATH_MODE_IDX_INVALID
            && let Some(mode) = active_modes.get(src_idx as usize)
            && mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
        {
            let sm = unsafe { mode.Anonymous.sourceMode };
            let (eff_w, eff_h) = rotated_monitor_size(
                sm.width,
                sm.height,
                active_paths[active_idx].targetInfo.rotation,
            );
            let same_size = eff_w as u32 == target_size.0 && eff_h as u32 == target_size.1;
            let same_pos = sm.position.x == park_pos.x && sm.position.y == park_pos.y;
            let phys_at_origin = primary_info.position.x == 0 && primary_info.position.y == 0;
            if same_size && same_pos && phys_at_origin {
                if let Some(pct) = primary_info.dpi_percent {
                    let _ = sync_source_dpi_percent(&active_paths[active_idx], pct);
                }
                if let Some((rc, _, _)) = query_monitor_bounds(&dev_name) {
                    set_warm_vdd_state(Some(ParkedVddState {
                        device_name: dev_name,
                        rect: rc,
                        managed_by_us: true,
                    }));
                }
                return Ok(true);
            }
            if same_size && phys_at_origin {
                let mut modes = active_modes.clone();
                modes[src_idx as usize].Anonymous.sourceMode.position = park_pos;
                if apply_position_only_display_config(&active_paths, &modes).is_ok() {
                    if let Some(pct) = primary_info.dpi_percent {
                        let _ = sync_source_dpi_percent(&active_paths[active_idx], pct);
                    }
                    if let Some((rc, _, _)) = query_monitor_bounds(&dev_name) {
                        set_warm_vdd_state(Some(ParkedVddState {
                            device_name: dev_name.clone(),
                            rect: rc,
                            managed_by_us: true,
                        }));
                    }
                    crate::diag::log(&format!(
                        "vdd_warm_park repositioned(3to3) dev={dev_name} pos=({},{})",
                        park_pos.x, park_pos.y
                    ));
                    return Ok(true);
                }
            }
        }
    }

    let tw = Instant::now();
    let (all_paths, all_modes, vdd_idx) = resolve_cold_vdd_path(&mut vdd_instances, target_size)?;
    let (new_paths, new_modes) = build_parked_display_config(
        &active_paths,
        &active_modes,
        &all_paths,
        &all_modes,
        vdd_idx,
        &vdd_instances,
        target_size,
        park_pos,
    )?;
    let (need_client, _) = suppress_animations_for_topology_switch(false, false, "vdd_warm_park");
    apply_display_config(&new_paths, &new_modes, false)?;
    if need_client {
        schedule_animations_restore_async(1200, "vdd_warm_park_done");
    }

    if let Ok((cur_paths, _)) = query_display_config(QDC_ONLY_ACTIVE_PATHS)
        && let Some(idx) = find_mtt_vdd_path_index(&cur_paths, &vdd_instances)
    {
        if let Some(pct) = primary_info.dpi_percent {
            let _ = sync_source_dpi_percent(&cur_paths[idx], pct);
        }
        if let Some(dev_name) = query_source_device_name(&cur_paths[idx])
            && let Some((rc, _, _)) = query_monitor_bounds(&dev_name)
        {
            crate::diag::log(&format!(
                "vdd_warm_park OK dev={dev_name} rect=({},{},{}x{}) ms={}",
                rc.left,
                rc.top,
                rc.right - rc.left,
                rc.bottom - rc.top,
                tw.elapsed().as_millis()
            ));
            set_warm_vdd_state(Some(ParkedVddState {
                device_name: dev_name,
                rect: rc,
                managed_by_us: true,
            }));
            return Ok(true);
        }
    }
    Ok(false)
}

/// 未锁屏收到 `WM_DISPLAYCHANGE` 时刷新热备虚拟屏缓存；若物理屏分辨率变化导致重叠则自动重停靠。
pub fn refresh_warm_vdd_after_display_change() {
    if !is_warm_vdd_managed_by_us() {
        return;
    }
    let vdd_instances = list_mtt_vdd_instance_ids();
    let Ok((active_paths, active_modes)) = query_display_config(QDC_ONLY_ACTIVE_PATHS) else {
        return;
    };
    let Some(vdd_idx) = find_mtt_vdd_path_index(&active_paths, &vdd_instances) else {
        set_warm_vdd_state(None);
        return;
    };
    let Some(dev_name) = query_source_device_name(&active_paths[vdd_idx]) else {
        return;
    };
    let Some((vdd_rc, _, _)) = query_monitor_bounds(&dev_name) else {
        return;
    };
    let phys_plans = collect_physical_plans(&active_paths, &active_modes, &vdd_instances);
    let overlaps_phys = phys_plans.iter().any(|p| {
        rects_overlap_i32(
            vdd_rc,
            RECT {
                left: p.x,
                top: p.y,
                right: p.x.saturating_add(p.width.max(1)),
                bottom: p.y.saturating_add(p.height.max(1)),
            },
        )
    });
    if overlaps_phys {
        let _ = ensure_vdd_warm_parked();
    } else {
        set_warm_vdd_state(Some(ParkedVddState {
            device_name: dev_name,
            rect: vdd_rc,
            managed_by_us: true,
        }));
    }
}

/// 未锁屏轻量防越界守卫（不挂鼠标钩子、不占用 `ClipCursor`）：
/// 若光标偶然穿过左上 1px 邻接点进入停靠虚拟屏则立即弹回物理屏，并定期将误入停靠屏的窗口拉回主物理屏。
pub fn enforce_unlocked_warm_vdd_guard(rescue_windows: bool) {
    let state = warm_vdd_state().lock().ok().and_then(|g| g.clone());
    let Some(info) = state else {
        return;
    };
    if !info.managed_by_us {
        return;
    }
    let mut pt = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut pt) } != 0
        && pt.x >= info.rect.left
        && pt.x < info.rect.right
        && pt.y >= info.rect.top
        && pt.y < info.rect.bottom
    {
        let bounce_x = pt.x.max(info.rect.right);
        let bounce_y = pt.y.max(info.rect.bottom.saturating_sub(1));
        unsafe {
            let _ = SetCursorPos(bounce_x, bounce_y);
        }
    }
    if rescue_windows {
        rescue_offscreen_windows(std::slice::from_ref(&info.device_name));
    }
}

/// 退出程序、关机、关闭「虚拟屏扩展模式」或执行 `--restore-display` 时干净卸载热备虚拟屏（`3 -> 2`）。
pub fn teardown_warm_vdd(force_if_unmanaged_idle: bool) {
    let was_managed = is_warm_vdd_managed_by_us();
    set_warm_vdd_state(None);
    if !was_managed && !force_if_unmanaged_idle {
        return;
    }
    let vdd_instances = list_mtt_vdd_instance_ids();
    if vdd_instances.is_empty() {
        return;
    }
    let Ok((active_paths, active_modes)) = query_display_config(QDC_ONLY_ACTIVE_PATHS) else {
        return;
    };
    let Some(vdd_idx) = find_mtt_vdd_path_index(&active_paths, &vdd_instances) else {
        return;
    };
    if !was_managed
        && let Some(dev_name) = query_source_device_name(&active_paths[vdd_idx])
        && let Some((rc, _, _)) = query_monitor_bounds(&dev_name)
        && snapshot_migratable_windows()
            .iter()
            .any(|w| rect_center_in_rect(arr_to_rect(w.current_rect), rc))
    {
        return;
    }
    let Some((phys_paths, phys_modes)) =
        build_physical_only_restore_config(&active_paths, &active_modes, &vdd_instances)
    else {
        return;
    };
    let (need_client, _) = suppress_animations_for_topology_switch(false, false, "vdd_teardown");
    if apply_display_config(&phys_paths, &phys_modes, false).is_ok() {
        rescue_offscreen_windows(&[]);
        crate::diag::log("vdd_teardown detached warm MttVDD OK");
    }
    if need_client {
        restore_animations_now("vdd_teardown_done");
    }
}

/// 判断当前是否存在至少一块处于点亮活动态的物理显示器（非 `MttVDD`）。
/// 有活动物理屏时锁屏直接走 `ZBID_UIACCESS + WDA_EXCLUDEFROMCAPTURE` 零切屏路径（0ms 黑屏、0ms 收缩、0 窗口迁移）；
/// 仅当物理显示器全部断电/拔除（返回 `false`）且启用了虚拟屏扩展模式时，才拉起 `MttVDD` 承接无头桌面渲染。
pub fn has_any_active_physical_monitor() -> bool {
    let Ok((active_paths, _)) = query_display_config(QDC_ONLY_ACTIVE_PATHS) else {
        return true;
    };
    if active_paths.is_empty() {
        return false;
    }
    let vdd_instances = list_mtt_vdd_instance_ids();
    active_paths
        .iter()
        .any(|p| !is_path_mtt_vdd(p, &vdd_instances))
}

/// 返回当前主物理显示器的 GDI 设备名（如 `\\.\DISPLAY1`），用于在虚拟屏切屏前预先固定主遮罩归属。
pub fn current_primary_physical_device_name() -> Option<String> {
    let Ok((active_paths, active_modes)) = query_display_config(QDC_ONLY_ACTIVE_PATHS) else {
        return None;
    };
    let vdd_instances = list_mtt_vdd_instance_ids();
    find_primary_physical_info(&active_paths, &active_modes, &vdd_instances)
        .and_then(|info| info.device_name)
}

/// 返回当前活动的 `MttVDD` 显示器 GDI 设备名列表（用于在切换前预创建物理屏遮罩时跳过虚拟屏）。
pub fn active_mtt_vdd_device_names() -> Vec<String> {
    let vdd_instances = list_mtt_vdd_instance_ids();
    if vdd_instances.is_empty() {
        return Vec::new();
    }
    let Ok((active_paths, _)) = query_display_config(QDC_ONLY_ACTIVE_PATHS) else {
        return Vec::new();
    };
    active_paths
        .iter()
        .filter(|p| is_path_mtt_vdd(p, &vdd_instances))
        .filter_map(query_source_device_name)
        .collect()
}

/// 启动自检 / `--restore-display` / 卸载清理入口：若存在残留显示恢复文件则尝试恢复原物理拓扑。
pub fn recover_display_if_needed() -> Result<bool, String> {
    let path = default_recovery_path()?;
    if !path.exists() {
        return Ok(false);
    }
    let content = fs::read_to_string(&path).map_err(|e| format!("读取显示恢复文件失败：{e}"))?;
    let data = match parse_recovery_data(&content) {
        Ok(d) => d,
        Err(err) => {
            let _ = fs::remove_file(&path);
            return Err(format!("显示恢复文件损坏，已跳过自动恢复：{err}"));
        }
    };
    restore_display_and_windows(&data, None, true, false)?;
    let _ = fs::remove_file(&path);
    Ok(true)
}

fn restore_display_and_windows(
    data: &DisplayRecoveryData,
    hidden_taskbars: Option<&[isize]>,
    sync_anim_restore: bool,
    keep_vdd_warm: bool,
) -> Result<(), String> {
    clear_cursor_clip();

    let (need_client_anim, need_min_anim) = suppress_animations_for_topology_switch(
        data.restore_client_animation,
        data.restore_min_animate,
        "vdd_restore",
    );
    let need_restore_anim = need_client_anim || need_min_anim;
    let vdd_instances = list_mtt_vdd_instance_ids();
    let tr = Instant::now();

    let mut final_detached = false;
    let mut used_warm_3to3 = false;

    // 正常解锁（keep_vdd_warm=true）：走 3->3 原地坐标切换将物理主屏移回 (0,0)、虚拟屏退回热备位，彻底消除断屏 2~3s 黑屏
    if keep_vdd_warm
        && !vdd_instances.is_empty()
        && let Ok((cur_paths, cur_modes)) = query_display_config(QDC_ONLY_ACTIVE_PATHS)
        && let Some((warm_paths, warm_modes)) = try_build_inplace_unlocked_config(
            &cur_paths,
            &cur_modes,
            &data.paths,
            &data.modes,
            &vdd_instances,
            data.disconnect_vdd_on_restore,
        )
        && apply_position_only_display_config(&warm_paths, &warm_modes).is_ok()
    {
        used_warm_3to3 = true;
    }

    if !used_warm_3to3 {
        let (target_paths, target_modes, detached_vdd) =
            if data.disconnect_vdd_on_restore && !vdd_instances.is_empty() {
                if let Some((phys_paths, phys_modes)) =
                    build_physical_only_restore_config(&data.paths, &data.modes, &vdd_instances)
                {
                    (phys_paths, phys_modes, true)
                } else {
                    (data.paths.clone(), data.modes.clone(), false)
                }
            } else {
                (data.paths.clone(), data.modes.clone(), false)
            };
        final_detached = detached_vdd;
        if let Err(primary_err) = apply_display_config(&target_paths, &target_modes, false) {
            if detached_vdd {
                final_detached = false;
                if let Err(fallback_err) = apply_display_config(&data.paths, &data.modes, false) {
                    restore_secondary_taskbars(hidden_taskbars);
                    if need_restore_anim {
                        restore_animations_now("vdd_restore_err");
                    }
                    return Err(fallback_err);
                }
            } else {
                restore_secondary_taskbars(hidden_taskbars);
                if need_restore_anim {
                    restore_animations_now("vdd_restore_err");
                }
                return Err(primary_err);
            }
        }
        if final_detached {
            set_warm_vdd_state(None);
        }
    }

    // 轮询等待原主物理显示器切回 (0, 0)（热备 3->3 模式下无需等待虚拟屏断开）
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let vdd_gone = if final_detached {
            query_display_config(QDC_ONLY_ACTIVE_PATHS)
                .map(|(paths, _)| find_mtt_vdd_path_index(&paths, &vdd_instances).is_none())
                .unwrap_or(false)
        } else {
            true
        };
        let primary_ready = match data.primary_device.as_deref() {
            Some(dev) => {
                query_monitor_bounds(dev)
                    .is_some_and(|(rc, _, is_primary)| is_primary && rc.left == 0 && rc.top == 0)
                    || current_primary_physical_device_name()
                        .and_then(|cur| query_monitor_bounds(&cur))
                        .is_some_and(|(rc, _, is_primary)| {
                            is_primary && rc.left == 0 && rc.top == 0
                        })
            }
            None => true,
        };
        if vdd_gone && primary_ready {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    // 更新热备停靠状态并构建需对业务窗口隐藏/排除的虚拟屏设备列表
    let mut excluded_vdd_devices = Vec::new();
    if !final_detached
        && let Ok((cur_paths, _)) = query_display_config(QDC_ONLY_ACTIVE_PATHS)
        && let Some(idx) = find_mtt_vdd_path_index(&cur_paths, &vdd_instances)
        && let Some(dev_name) = query_source_device_name(&cur_paths[idx])
        && let Some((rc, _, _)) = query_monitor_bounds(&dev_name)
    {
        if data.disconnect_vdd_on_restore {
            excluded_vdd_devices.push(dev_name.clone());
        }
        set_warm_vdd_state(Some(ParkedVddState {
            device_name: dev_name,
            rect: rc,
            managed_by_us: data.disconnect_vdd_on_restore,
        }));
    }

    restore_secondary_taskbars(hidden_taskbars);
    if need_restore_anim {
        notify_shell_taskbars_animation_change();
    }

    let twr = Instant::now();
    restore_windows(&data.windows, &excluded_vdd_devices);
    rescue_offscreen_windows(&excluded_vdd_devices);
    restore_window_z_order(&data.windows);
    restore_foreground_window(data.foreground_hwnd, data.foreground_pid, &data.windows);

    if need_restore_anim {
        if sync_anim_restore {
            restore_animations_now("vdd_restore_sync");
        } else {
            schedule_animations_restore_async(2500, "vdd_restore_async");
        }
    }
    crate::diag::log(&format!(
        "vdd_restore warm_3to3={used_warm_3to3} detached={final_detached} restore_anim={need_restore_anim} win+z+fg={}ms total={}ms",
        twr.elapsed().as_millis(),
        tr.elapsed().as_millis()
    ));
    Ok(())
}

pub fn hide_secondary_taskbars() -> Vec<isize> {
    let class_w = to_wide("Shell_SecondaryTrayWnd");
    let mut hidden = Vec::new();
    let mut cur = null_mut();
    loop {
        cur = unsafe { FindWindowExW(null_mut(), cur, class_w.as_ptr(), null()) };
        if cur.is_null() {
            break;
        }
        if unsafe { IsWindowVisible(cur) } != 0 {
            unsafe {
                let _ = ShowWindow(cur, SW_HIDE);
            }
            hidden.push(cur as isize);
        }
    }
    hidden
}

fn restore_secondary_taskbars(hidden_handles: Option<&[isize]>) {
    if let Some(handles) = hidden_handles {
        let mut class_buf = [0u16; 64];
        for &raw in handles {
            let hwnd = raw as HWND;
            if hwnd.is_null() || unsafe { IsWindow(hwnd) } == 0 {
                continue;
            }
            let len =
                unsafe { GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32) };
            if len > 0
                && String::from_utf16_lossy(&class_buf[..len as usize]) == "Shell_SecondaryTrayWnd"
            {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                }
            }
        }
        return;
    }

    // 崩溃恢复场景无内存句柄清单，兜底恢复全部 Shell_SecondaryTrayWnd
    let class_w = to_wide("Shell_SecondaryTrayWnd");
    let mut cur = null_mut();
    loop {
        cur = unsafe { FindWindowExW(null_mut(), cur, class_w.as_ptr(), null()) };
        if cur.is_null() {
            break;
        }
        unsafe {
            let _ = ShowWindow(cur, SW_SHOW);
        }
    }
}

fn apply_cursor_clip(rect: RECT) {
    unsafe {
        let _ = ClipCursor(&rect);
    }
}

fn ensure_cursor_clip(expected: RECT) {
    let mut cur = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let ok = unsafe { GetClipCursor(&mut cur) } != 0;
    if !ok || !rect_eq(cur, expected) {
        apply_cursor_clip(expected);
    }
}

fn clear_cursor_clip() {
    unsafe {
        let _ = ClipCursor(null());
    }
}

fn query_display_config(
    flags: u32,
) -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>), String> {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    loop {
        let sz_rc = unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
        if sz_rc != ERROR_SUCCESS {
            return Err(format!("GetDisplayConfigBufferSizes 失败（code={sz_rc}）"));
        }
        let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> =
            unsafe { vec![std::mem::zeroed(); path_count as usize] };
        let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> =
            unsafe { vec![std::mem::zeroed(); mode_count as usize] };
        let q_rc = unsafe {
            QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                null_mut(),
            )
        };
        if q_rc == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if q_rc != ERROR_SUCCESS {
            return Err(format!("QueryDisplayConfig 失败（code={q_rc}）"));
        }
        paths.truncate(path_count as usize);
        modes.truncate(mode_count as usize);
        return Ok((paths, modes));
    }
}

fn apply_display_config(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
    save_to_database: bool,
) -> Result<(), String> {
    let mut flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES;
    if save_to_database {
        flags |= SDC_SAVE_TO_DATABASE;
    }
    let rc = unsafe {
        SetDisplayConfig(
            paths.len() as u32,
            paths.as_ptr(),
            modes.len() as u32,
            modes.as_ptr(),
            flags,
        )
    };
    if rc != ERROR_SUCCESS as i32 {
        return Err(format!("SetDisplayConfig 应用显示拓扑失败（code={rc}）"));
    }
    Ok(())
}

/// 仅针对已活动 `3 -> 3` 显示路径做原地 `sourceMode.position` 桌面坐标平移：
/// - 优先不带 `SDC_ALLOW_CHANGES`、不带 `SDC_NO_OPTIMIZATION`、不带 `SDC_SAVE_TO_DATABASE` 直接提交，
///   使 `dxgkrnl` 识别到所有路径、`targetMode` 时序及源分辨率 100% 未变，从而跳过 WDDM 硬件重设与跨显卡交换链重建；
/// - 仅在极少数驱动返回非零时回退附加 `SDC_ALLOW_CHANGES`。
fn apply_position_only_display_config(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
) -> Result<(), String> {
    let exact_flags = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG;
    let rc = unsafe {
        SetDisplayConfig(
            paths.len() as u32,
            paths.as_ptr(),
            modes.len() as u32,
            modes.as_ptr(),
            exact_flags,
        )
    };
    if rc == ERROR_SUCCESS as i32 {
        return Ok(());
    }
    let fallback_flags = exact_flags | SDC_ALLOW_CHANGES;
    let rc2 = unsafe {
        SetDisplayConfig(
            paths.len() as u32,
            paths.as_ptr(),
            modes.len() as u32,
            modes.as_ptr(),
            fallback_flags,
        )
    };
    crate::diag::log(&format!(
        "apply_position_only_display_config exact_rc={rc} fallback_rc={rc2}"
    ));
    if rc2 != ERROR_SUCCESS as i32 {
        return Err(format!("SetDisplayConfig 坐标平移失败（code={rc2}）"));
    }
    Ok(())
}

fn is_path_mtt_vdd(path: &DISPLAYCONFIG_PATH_INFO, vdd_instances: &[String]) -> bool {
    !vdd_instances.is_empty()
        && query_adapter_device_path(path).is_some_and(|ap| {
            vdd_instances
                .iter()
                .any(|inst| instance_id_matches_adapter_path(inst, &ap))
        })
}

fn same_target_endpoint(a: &DISPLAYCONFIG_PATH_INFO, b: &DISPLAYCONFIG_PATH_INFO) -> bool {
    a.targetInfo.adapterId.LowPart == b.targetInfo.adapterId.LowPart
        && a.targetInfo.adapterId.HighPart == b.targetInfo.adapterId.HighPart
        && a.targetInfo.id == b.targetInfo.id
}

fn collect_physical_plans(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
    vdd_instances: &[String],
) -> Vec<MonitorRectPlan> {
    let mut out = Vec::new();
    for path in paths {
        if is_path_mtt_vdd(path, vdd_instances) {
            continue;
        }
        let src_idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
        if src_idx == DISPLAYCONFIG_PATH_MODE_IDX_INVALID {
            continue;
        }
        let Some(mode) = modes.get(src_idx as usize) else {
            continue;
        };
        if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            continue;
        }
        let sm = unsafe { mode.Anonymous.sourceMode };
        let (eff_w, eff_h) = rotated_monitor_size(sm.width, sm.height, path.targetInfo.rotation);
        out.push(MonitorRectPlan {
            x: sm.position.x,
            y: sm.position.y,
            width: eff_w,
            height: eff_h,
        });
    }
    out
}

fn query_adapter_device_path(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut info: DISPLAYCONFIG_ADAPTER_NAME = unsafe { std::mem::zeroed() };
    info.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
        size: size_of::<DISPLAYCONFIG_ADAPTER_NAME>() as u32,
        adapterId: path.sourceInfo.adapterId,
        id: path.sourceInfo.id,
    };
    if unsafe { DisplayConfigGetDeviceInfo(&mut info.header) } != ERROR_SUCCESS as i32 {
        return None;
    }
    let len = info
        .adapterDevicePath
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.adapterDevicePath.len());
    if len == 0 {
        None
    } else {
        Some(String::from_utf16_lossy(&info.adapterDevicePath[..len]))
    }
}

fn query_source_device_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut info: DISPLAYCONFIG_SOURCE_DEVICE_NAME = unsafe { std::mem::zeroed() };
    info.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
        size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
        adapterId: path.sourceInfo.adapterId,
        id: path.sourceInfo.id,
    };
    if unsafe { DisplayConfigGetDeviceInfo(&mut info.header) } != ERROR_SUCCESS as i32 {
        return None;
    }
    let len = info
        .viewGdiDeviceName
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.viewGdiDeviceName.len());
    if len == 0 {
        None
    } else {
        Some(String::from_utf16_lossy(&info.viewGdiDeviceName[..len]))
    }
}

fn find_mtt_vdd_path_index(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    vdd_instances: &[String],
) -> Option<usize> {
    paths.iter().position(|p| is_path_mtt_vdd(p, vdd_instances))
}

fn query_source_dpi_percent(path: &DISPLAYCONFIG_PATH_INFO) -> Option<u32> {
    let mut pkt = DisplayConfigSourceDpiScaleGet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE,
            size: size_of::<DisplayConfigSourceDpiScaleGet>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        min_scale_rel: 0,
        cur_scale_rel: 0,
        max_scale_rel: 0,
    };
    if unsafe { DisplayConfigGetDeviceInfo(&mut pkt.header) } != ERROR_SUCCESS as i32 {
        return None;
    }
    let rec_idx = -pkt.min_scale_rel;
    let cur_idx = rec_idx + pkt.cur_scale_rel;
    if rec_idx < 0 || cur_idx < 0 {
        return None;
    }
    DPI_SCALE_VALS.get(cur_idx as usize).copied()
}

/// 若目标显示源的当前 DPI 缩放百分比与期望值不一致，则对齐至最接近档位并返回是否发生了实际变更。
fn sync_source_dpi_percent(path: &DISPLAYCONFIG_PATH_INFO, target_pct: u32) -> bool {
    let mut pkt = DisplayConfigSourceDpiScaleGet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE,
            size: size_of::<DisplayConfigSourceDpiScaleGet>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        min_scale_rel: 0,
        cur_scale_rel: 0,
        max_scale_rel: 0,
    };
    if unsafe { DisplayConfigGetDeviceInfo(&mut pkt.header) } != ERROR_SUCCESS as i32 {
        return false;
    }
    let rec_idx = -pkt.min_scale_rel;
    let max_idx_raw = rec_idx + pkt.max_scale_rel;
    if rec_idx < 0 || max_idx_raw < 0 {
        return false;
    }
    let max_idx = (max_idx_raw as usize).min(DPI_SCALE_VALS.len() - 1);
    let Some((best_idx, &best_pct)) = DPI_SCALE_VALS[..=max_idx]
        .iter()
        .enumerate()
        .min_by_key(|&(_, &pct)| pct.abs_diff(target_pct))
    else {
        return false;
    };
    let desired_rel = (best_idx as i32) - rec_idx;
    if desired_rel == pkt.cur_scale_rel {
        return false;
    }
    let set_pkt = DisplayConfigSourceDpiScaleSet {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_SET_DPI_SCALE,
            size: size_of::<DisplayConfigSourceDpiScaleSet>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        scale_rel: desired_rel,
    };
    let rc = unsafe { DisplayConfigSetDeviceInfo(&set_pkt.header) };
    crate::diag::log(&format!(
        "vdd_session sync_source_dpi target={target_pct}% applied={best_pct}% rel={}->{} rc={rc}",
        pkt.cur_scale_rel, desired_rel
    ));
    rc == ERROR_SUCCESS as i32
}

struct PrimaryPhysicalInfo {
    device_name: Option<String>,
    size: (u32, u32),
    dpi_percent: Option<u32>,
    position: POINTL,
}

fn find_primary_physical_info(
    paths: &[DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
    vdd_instances: &[String],
) -> Option<PrimaryPhysicalInfo> {
    let extract = |path: &DISPLAYCONFIG_PATH_INFO| -> Option<PrimaryPhysicalInfo> {
        let mode_idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
        if mode_idx == DISPLAYCONFIG_PATH_MODE_IDX_INVALID {
            return None;
        }
        let mode = modes.get(mode_idx as usize)?;
        if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            return None;
        }
        let sm = unsafe { mode.Anonymous.sourceMode };
        let (eff_w, eff_h) = rotated_monitor_size(sm.width, sm.height, path.targetInfo.rotation);
        Some(PrimaryPhysicalInfo {
            device_name: query_source_device_name(path),
            size: (eff_w.max(1) as u32, eff_h.max(1) as u32),
            dpi_percent: query_source_dpi_percent(path),
            position: sm.position,
        })
    };

    for path in paths.iter().filter(|p| !is_path_mtt_vdd(p, vdd_instances)) {
        if let Some(info) = extract(path)
            && info.position.x == 0
            && info.position.y == 0
        {
            return Some(info);
        }
    }
    for path in paths.iter().filter(|p| !is_path_mtt_vdd(p, vdd_instances)) {
        if let Some(info) = extract(path) {
            return Some(info);
        }
    }
    paths.first().and_then(extract)
}

/// 当 `MttVDD` 已处于热备活动态且分辨率匹配时，原样保留 `paths` 顺序与全部 `targetMode`，仅原地改写 `sourceMode.position`。
fn try_build_inplace_locked_config(
    orig_paths: &[DISPLAYCONFIG_PATH_INFO],
    orig_modes: &[DISPLAYCONFIG_MODE_INFO],
    vdd_instances: &[String],
    target_size: (u32, u32),
) -> Option<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
    let vdd_indices: Vec<usize> = orig_paths
        .iter()
        .enumerate()
        .filter_map(|(i, p)| is_path_mtt_vdd(p, vdd_instances).then_some(i))
        .collect();
    if vdd_indices.len() != 1 {
        return None;
    }
    let vdd_path_idx = vdd_indices[0];
    let vdd_src_idx = unsafe { orig_paths[vdd_path_idx].sourceInfo.Anonymous.modeInfoIdx };
    if vdd_src_idx == DISPLAYCONFIG_PATH_MODE_IDX_INVALID {
        return None;
    }
    let vdd_mode = orig_modes.get(vdd_src_idx as usize)?;
    if vdd_mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
        return None;
    }
    let vdd_sm = unsafe { vdd_mode.Anonymous.sourceMode };
    let (vdd_eff_w, vdd_eff_h) = rotated_monitor_size(
        vdd_sm.width,
        vdd_sm.height,
        orig_paths[vdd_path_idx].targetInfo.rotation,
    );
    let req_w = target_size.0.max(800) as i32;
    let req_h = target_size.1.max(600) as i32;
    if vdd_eff_w != req_w || vdd_eff_h != req_h {
        return None;
    }

    let mut used_src_indices = vec![vdd_src_idx as usize];
    let mut phys_src_indices = Vec::new();
    let mut phys_plans = Vec::new();
    for (idx, path) in orig_paths.iter().enumerate() {
        if idx == vdd_path_idx {
            continue;
        }
        let src_idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
        if src_idx == DISPLAYCONFIG_PATH_MODE_IDX_INVALID {
            return None;
        }
        let src_usize = src_idx as usize;
        // 若物理屏处于复制/克隆模式（多条路径共享同一 sourceMode），回退完整拓扑构建
        if used_src_indices.contains(&src_usize) {
            return None;
        }
        let mode = orig_modes.get(src_usize)?;
        if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            return None;
        }
        let sm = unsafe { mode.Anonymous.sourceMode };
        let (eff_w, eff_h) = rotated_monitor_size(sm.width, sm.height, path.targetInfo.rotation);
        used_src_indices.push(src_usize);
        phys_src_indices.push(src_usize);
        phys_plans.push(MonitorRectPlan {
            x: sm.position.x,
            y: sm.position.y,
            width: eff_w,
            height: eff_h,
        });
    }
    if phys_plans.is_empty() {
        return None;
    }

    let (virt_pos, phys_positions) =
        compute_extended_positions((vdd_eff_w, vdd_eff_h), &phys_plans);
    let mut new_modes = orig_modes.to_vec();
    new_modes[vdd_src_idx as usize]
        .Anonymous
        .sourceMode
        .position = virt_pos;
    for (src_usize, pos) in phys_src_indices.into_iter().zip(phys_positions) {
        new_modes[src_usize].Anonymous.sourceMode.position = pos;
    }
    Some((orig_paths.to_vec(), new_modes))
}

/// 正常解锁时基于当前活动 `3 -> 3` 路径，将物理屏原地还原至锁屏前坐标，并将 `MttVDD` 原地移回 1px 热备停靠位。
fn try_build_inplace_unlocked_config(
    cur_paths: &[DISPLAYCONFIG_PATH_INFO],
    cur_modes: &[DISPLAYCONFIG_MODE_INFO],
    saved_paths: &[DISPLAYCONFIG_PATH_INFO],
    saved_modes: &[DISPLAYCONFIG_MODE_INFO],
    vdd_instances: &[String],
    park_vdd_at_corner: bool,
) -> Option<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
    let vdd_indices: Vec<usize> = cur_paths
        .iter()
        .enumerate()
        .filter_map(|(i, p)| is_path_mtt_vdd(p, vdd_instances).then_some(i))
        .collect();
    if vdd_indices.len() != 1 {
        return None;
    }
    let vdd_cur_idx = vdd_indices[0];
    let vdd_src_idx = unsafe { cur_paths[vdd_cur_idx].sourceInfo.Anonymous.modeInfoIdx };
    if vdd_src_idx == DISPLAYCONFIG_PATH_MODE_IDX_INVALID {
        return None;
    }
    let vdd_mode = cur_modes.get(vdd_src_idx as usize)?;
    if vdd_mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
        return None;
    }
    let vdd_sm = unsafe { vdd_mode.Anonymous.sourceMode };
    let (vdd_eff_w, vdd_eff_h) = rotated_monitor_size(
        vdd_sm.width,
        vdd_sm.height,
        cur_paths[vdd_cur_idx].targetInfo.rotation,
    );

    let mut used_src_indices = vec![vdd_src_idx as usize];
    let mut new_modes = cur_modes.to_vec();
    let mut restored_phys_plans = Vec::new();

    for (idx, cur_p) in cur_paths.iter().enumerate() {
        if idx == vdd_cur_idx {
            continue;
        }
        let cur_src_idx = unsafe { cur_p.sourceInfo.Anonymous.modeInfoIdx };
        if cur_src_idx == DISPLAYCONFIG_PATH_MODE_IDX_INVALID {
            return None;
        }
        let cur_src_usize = cur_src_idx as usize;
        if used_src_indices.contains(&cur_src_usize) {
            return None;
        }
        let cur_m = cur_modes.get(cur_src_usize)?;
        if cur_m.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            return None;
        }
        let saved_p = saved_paths
            .iter()
            .find(|sp| !is_path_mtt_vdd(sp, vdd_instances) && same_target_endpoint(cur_p, sp))?;
        let saved_src_idx = unsafe { saved_p.sourceInfo.Anonymous.modeInfoIdx };
        if saved_src_idx == DISPLAYCONFIG_PATH_MODE_IDX_INVALID {
            return None;
        }
        let saved_m = saved_modes.get(saved_src_idx as usize)?;
        if saved_m.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            return None;
        }
        let saved_sm = unsafe { saved_m.Anonymous.sourceMode };
        let cur_sm = unsafe { cur_m.Anonymous.sourceMode };
        if cur_sm.width != saved_sm.width
            || cur_sm.height != saved_sm.height
            || cur_p.targetInfo.rotation != saved_p.targetInfo.rotation
        {
            return None;
        }
        new_modes[cur_src_usize].Anonymous.sourceMode.position = saved_sm.position;
        let (eff_w, eff_h) =
            rotated_monitor_size(saved_sm.width, saved_sm.height, saved_p.targetInfo.rotation);
        restored_phys_plans.push(MonitorRectPlan {
            x: saved_sm.position.x,
            y: saved_sm.position.y,
            width: eff_w,
            height: eff_h,
        });
        used_src_indices.push(cur_src_usize);
    }

    let expected_phys_count = saved_paths
        .iter()
        .filter(|sp| !is_path_mtt_vdd(sp, vdd_instances))
        .count();
    if restored_phys_plans.is_empty()
        || restored_phys_plans.len() != expected_phys_count
        || !restored_phys_plans.iter().any(|p| p.x == 0 && p.y == 0)
    {
        return None;
    }

    let target_vdd_pos = if !park_vdd_at_corner
        && let Some(saved_vdd_p) = saved_paths
            .iter()
            .find(|sp| is_path_mtt_vdd(sp, vdd_instances))
        && let saved_idx = unsafe { saved_vdd_p.sourceInfo.Anonymous.modeInfoIdx }
        && saved_idx != DISPLAYCONFIG_PATH_MODE_IDX_INVALID
        && let Some(saved_m) = saved_modes.get(saved_idx as usize)
        && saved_m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
    {
        unsafe { saved_m.Anonymous.sourceMode.position }
    } else {
        compute_parked_virtual_position((vdd_eff_w, vdd_eff_h), &restored_phys_plans)
    };
    new_modes[vdd_src_idx as usize]
        .Anonymous
        .sourceMode
        .position = target_vdd_pos;
    Some((cur_paths.to_vec(), new_modes))
}

#[allow(clippy::too_many_arguments)]
fn build_parked_display_config(
    orig_paths: &[DISPLAYCONFIG_PATH_INFO],
    orig_modes: &[DISPLAYCONFIG_MODE_INFO],
    all_paths: &[DISPLAYCONFIG_PATH_INFO],
    all_modes: &[DISPLAYCONFIG_MODE_INFO],
    vdd_path_idx: usize,
    vdd_instances: &[String],
    target_size: (u32, u32),
    park_pos: POINTL,
) -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>), String> {
    let mut new_paths = Vec::new();
    let mut new_modes = Vec::new();

    // 1. 所有物理显示器保持原有顺序、原有坐标与原有主屏 (0, 0) 完全不动
    for path in orig_paths {
        if is_path_mtt_vdd(path, vdd_instances) {
            continue;
        }
        let src_idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
        if src_idx == DISPLAYCONFIG_PATH_MODE_IDX_INVALID {
            continue;
        }
        let Some(&src_mode) = orig_modes.get(src_idx as usize) else {
            continue;
        };
        if src_mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            continue;
        }
        let mut cloned = *path;
        cloned.flags |= DISPLAYCONFIG_PATH_ACTIVE;
        cloned.sourceInfo.Anonymous.modeInfoIdx = new_modes.len() as u32;
        new_modes.push(src_mode);

        let tgt_idx = unsafe { cloned.targetInfo.Anonymous.modeInfoIdx };
        if tgt_idx != DISPLAYCONFIG_PATH_MODE_IDX_INVALID
            && let Some(&tgt_mode) = orig_modes.get(tgt_idx as usize)
        {
            cloned.targetInfo.Anonymous.modeInfoIdx = new_modes.len() as u32;
            new_modes.push(tgt_mode);
        } else {
            cloned.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        }
        new_paths.push(cloned);
    }
    if new_paths.is_empty() {
        return Err("未找到活动物理显示器，无法挂载热备虚拟屏".to_string());
    }

    // 2. 将 MttVDD 虚拟显示器追加在末尾并停靠在 1px 左上外侧角点
    let mut vdd_path = all_paths[vdd_path_idx];
    vdd_path.flags |= DISPLAYCONFIG_PATH_ACTIVE;
    let mut vdd_src_mode: DISPLAYCONFIG_MODE_INFO = unsafe { std::mem::zeroed() };
    vdd_src_mode.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
    vdd_src_mode.id = vdd_path.sourceInfo.id;
    vdd_src_mode.adapterId = vdd_path.sourceInfo.adapterId;
    unsafe {
        let sm = &mut vdd_src_mode.Anonymous.sourceMode;
        sm.width = target_size.0.max(800);
        sm.height = target_size.1.max(600);
        sm.pixelFormat = DISPLAYCONFIG_PIXELFORMAT_32BPP;
        sm.position = park_pos;
    }
    vdd_path.sourceInfo.Anonymous.modeInfoIdx = new_modes.len() as u32;
    new_modes.push(vdd_src_mode);

    let old_tgt_idx = unsafe { vdd_path.targetInfo.Anonymous.modeInfoIdx };
    if old_tgt_idx != DISPLAYCONFIG_PATH_MODE_IDX_INVALID
        && let Some(&tgt_mode) = all_modes.get(old_tgt_idx as usize)
    {
        vdd_path.targetInfo.Anonymous.modeInfoIdx = new_modes.len() as u32;
        new_modes.push(tgt_mode);
    } else {
        vdd_path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
    }
    new_paths.push(vdd_path);

    Ok((new_paths, new_modes))
}

fn build_extended_display_config(
    orig_paths: &[DISPLAYCONFIG_PATH_INFO],
    orig_modes: &[DISPLAYCONFIG_MODE_INFO],
    all_paths: &[DISPLAYCONFIG_PATH_INFO],
    all_modes: &[DISPLAYCONFIG_MODE_INFO],
    vdd_path_idx: usize,
    vdd_instances: &[String],
    target_size: (u32, u32),
) -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>), String> {
    let mut new_paths = Vec::new();
    let mut new_modes = Vec::new();

    // 1. 虚拟显示器作为主屏放在 (0, 0)
    let mut vdd_path = all_paths[vdd_path_idx];
    vdd_path.flags |= DISPLAYCONFIG_PATH_ACTIVE;

    let mut vdd_src_mode: DISPLAYCONFIG_MODE_INFO = unsafe { std::mem::zeroed() };
    vdd_src_mode.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;
    vdd_src_mode.id = vdd_path.sourceInfo.id;
    vdd_src_mode.adapterId = vdd_path.sourceInfo.adapterId;
    unsafe {
        let sm = &mut vdd_src_mode.Anonymous.sourceMode;
        sm.width = target_size.0.max(800);
        sm.height = target_size.1.max(600);
        sm.pixelFormat = DISPLAYCONFIG_PIXELFORMAT_32BPP;
        sm.position = POINTL { x: 0, y: 0 };
    }
    let vdd_src_idx = new_modes.len() as u32;
    new_modes.push(vdd_src_mode);
    vdd_path.sourceInfo.Anonymous.modeInfoIdx = vdd_src_idx;

    let old_tgt_idx = unsafe { vdd_path.targetInfo.Anonymous.modeInfoIdx };
    if old_tgt_idx != DISPLAYCONFIG_PATH_MODE_IDX_INVALID
        && let Some(&tgt_mode) = all_modes.get(old_tgt_idx as usize)
    {
        vdd_path.targetInfo.Anonymous.modeInfoIdx = new_modes.len() as u32;
        new_modes.push(tgt_mode);
    } else {
        vdd_path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
    }
    new_paths.push(vdd_path);

    // 2. 所有原物理活动显示器保持点亮，按顺序平铺在虚拟主屏右侧
    let mut phys_sizes = Vec::new();
    let mut phys_items = Vec::new();
    for path in orig_paths {
        if is_path_mtt_vdd(path, vdd_instances) {
            continue;
        }
        let src_idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
        if src_idx == DISPLAYCONFIG_PATH_MODE_IDX_INVALID {
            continue;
        }
        let Some(&src_mode) = orig_modes.get(src_idx as usize) else {
            continue;
        };
        if src_mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            continue;
        }
        let sm = unsafe { src_mode.Anonymous.sourceMode };
        let (eff_w, eff_h) = rotated_monitor_size(sm.width, sm.height, path.targetInfo.rotation);
        crate::diag::log(&format!(
            "vdd_orig dev={:?} rot={} src={}x{} eff={}x{} pos=({},{})",
            query_source_device_name(path),
            path.targetInfo.rotation,
            sm.width,
            sm.height,
            eff_w,
            eff_h,
            sm.position.x,
            sm.position.y
        ));
        phys_sizes.push(MonitorRectPlan {
            x: sm.position.x,
            y: sm.position.y,
            width: eff_w,
            height: eff_h,
        });
        phys_items.push((*path, src_mode));
    }

    if phys_items.is_empty() {
        return Err("未找到可保持点亮的物理显示器路径".to_string());
    }

    let (_, positions) = compute_extended_positions(
        (target_size.0.max(800) as i32, target_size.1.max(600) as i32),
        &phys_sizes,
    );

    for ((mut path, mut src_mode), pos) in phys_items.into_iter().zip(positions) {
        let old_pos = unsafe { src_mode.Anonymous.sourceMode.position };
        crate::diag::log(&format!(
            "vdd_layout dev={:?} ({},{}) -> ({},{})",
            query_source_device_name(&path),
            old_pos.x,
            old_pos.y,
            pos.x,
            pos.y
        ));
        path.flags |= DISPLAYCONFIG_PATH_ACTIVE;
        src_mode.Anonymous.sourceMode.position = pos;
        let new_src_idx = new_modes.len() as u32;
        new_modes.push(src_mode);
        path.sourceInfo.Anonymous.modeInfoIdx = new_src_idx;

        let old_tgt_idx = unsafe { path.targetInfo.Anonymous.modeInfoIdx };
        if old_tgt_idx != DISPLAYCONFIG_PATH_MODE_IDX_INVALID
            && let Some(&tgt_mode) = orig_modes.get(old_tgt_idx as usize)
        {
            path.targetInfo.Anonymous.modeInfoIdx = new_modes.len() as u32;
            new_modes.push(tgt_mode);
        } else {
            path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        }
        new_paths.push(path);
    }

    Ok((new_paths, new_modes))
}

/// 从快照或当前活动配置中剔除 `MttVDD` 虚拟屏路径并重建紧凑 mode 索引；
/// 若剔除后没有任何物理屏位于 `(0, 0)`，自动以首个物理屏为原点平移归一化，确保主屏合法。
fn build_physical_only_restore_config(
    orig_paths: &[DISPLAYCONFIG_PATH_INFO],
    orig_modes: &[DISPLAYCONFIG_MODE_INFO],
    vdd_instances: &[String],
) -> Option<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
    let mut new_paths = Vec::new();
    let mut new_modes = Vec::new();
    for path in orig_paths {
        if is_path_mtt_vdd(path, vdd_instances) {
            continue;
        }
        let mut cloned = *path;
        cloned.flags |= DISPLAYCONFIG_PATH_ACTIVE;

        let src_idx = unsafe { cloned.sourceInfo.Anonymous.modeInfoIdx };
        if src_idx != DISPLAYCONFIG_PATH_MODE_IDX_INVALID
            && let Some(&src_mode) = orig_modes.get(src_idx as usize)
        {
            cloned.sourceInfo.Anonymous.modeInfoIdx = new_modes.len() as u32;
            new_modes.push(src_mode);
        } else {
            cloned.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        }

        let tgt_idx = unsafe { cloned.targetInfo.Anonymous.modeInfoIdx };
        if tgt_idx != DISPLAYCONFIG_PATH_MODE_IDX_INVALID
            && let Some(&tgt_mode) = orig_modes.get(tgt_idx as usize)
        {
            cloned.targetInfo.Anonymous.modeInfoIdx = new_modes.len() as u32;
            new_modes.push(tgt_mode);
        } else {
            cloned.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        }
        new_paths.push(cloned);
    }
    if new_paths.is_empty() {
        return None;
    }

    let has_origin = new_modes.iter().any(|m| {
        m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
            && unsafe {
                m.Anonymous.sourceMode.position.x == 0 && m.Anonymous.sourceMode.position.y == 0
            }
    });
    if !has_origin
        && let Some(anchor) = new_modes
            .iter()
            .find(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
            .map(|m| unsafe { m.Anonymous.sourceMode.position })
    {
        for m in &mut new_modes {
            if m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                unsafe {
                    m.Anonymous.sourceMode.position.x -= anchor.x;
                    m.Anonymous.sourceMode.position.y -= anchor.y;
                }
            }
        }
    }
    Some((new_paths, new_modes))
}

fn enumerate_active_monitors_filtered(excluded_devices: &[String]) -> Vec<(RECT, RECT, bool)> {
    struct EnumCtx<'a> {
        excluded: &'a [String],
        list: Vec<(RECT, RECT, bool)>,
    }
    unsafe extern "system" fn cb(hmon: HMONITOR, _hdc: HDC, _lprc: *mut RECT, data: LPARAM) -> i32 {
        let ctx = unsafe { &mut *(data as *mut EnumCtx<'_>) };
        let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(hmon, (&mut info as *mut MONITORINFOEXW).cast()) } != 0 {
            if !ctx.excluded.is_empty() {
                let len = info
                    .szDevice
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(info.szDevice.len());
                let name = String::from_utf16_lossy(&info.szDevice[..len]);
                if ctx.excluded.iter().any(|ex| ex.eq_ignore_ascii_case(&name)) {
                    return 1;
                }
            }
            ctx.list.push((
                info.monitorInfo.rcMonitor,
                info.monitorInfo.rcWork,
                (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
            ));
        }
        1
    }
    let mut ctx = EnumCtx {
        excluded: excluded_devices,
        list: Vec::new(),
    };
    unsafe {
        let _ = EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(cb),
            (&mut ctx as *mut EnumCtx<'_>) as LPARAM,
        );
    }
    ctx.list
}

fn query_monitor_bounds(device_name: &str) -> Option<(RECT, RECT, bool)> {
    struct SearchCtx<'a> {
        target: &'a str,
        found: Option<(RECT, RECT, bool)>,
    }
    unsafe extern "system" fn cb(hmon: HMONITOR, _hdc: HDC, _lprc: *mut RECT, data: LPARAM) -> i32 {
        let ctx = unsafe { &mut *(data as *mut SearchCtx<'_>) };
        let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(hmon, (&mut info as *mut MONITORINFOEXW).cast()) } != 0 {
            let len = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let name = String::from_utf16_lossy(&info.szDevice[..len]);
            if name.eq_ignore_ascii_case(ctx.target) {
                ctx.found = Some((
                    info.monitorInfo.rcMonitor,
                    info.monitorInfo.rcWork,
                    (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
                ));
                return 0;
            }
        }
        1
    }
    let mut ctx = SearchCtx {
        target: device_name,
        found: None,
    };
    unsafe {
        let _ = EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(cb),
            (&mut ctx as *mut SearchCtx<'_>) as LPARAM,
        );
    }
    ctx.found
}

fn snapshot_migratable_windows() -> Vec<SavedWindowEntry> {
    let out = Vec::new();
    let self_pid = std::process::id();

    unsafe extern "system" fn enum_proc(hwnd: HWND, l_param: LPARAM) -> i32 {
        let (self_pid, list) = unsafe { &mut *(l_param as *mut (u32, Vec<SavedWindowEntry>)) };
        let visible = unsafe { IsWindowVisible(hwnd) } != 0;
        if !visible {
            return 1;
        }
        let minimized = unsafe { IsIconic(hwnd) } != 0;
        let has_owner = !unsafe { GetWindow(hwnd, GW_OWNER) }.is_null();
        let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
        let is_tool_or_overlay =
            (ex_style & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT)) != 0;
        let mut pid = 0u32;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, &mut pid);
        }
        let same_pid = pid == *self_pid || pid == 0;

        let mut cloaked = 0u32;
        let is_cloaked = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED as u32,
                (&mut cloaked as *mut u32).cast(),
                size_of::<u32>() as u32,
            ) >= 0
                && cloaked != 0
        };

        let mut class_buf = [0u16; 128];
        let class_len =
            unsafe { GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32) };
        let class_name = if class_len > 0 {
            String::from_utf16_lossy(&class_buf[..class_len as usize])
        } else {
            String::new()
        };

        let mut current_rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if unsafe { GetWindowRect(hwnd, &mut current_rect) } == 0 {
            return 1;
        }
        let width = current_rect.right - current_rect.left;
        let height = current_rect.bottom - current_rect.top;

        if !should_migrate_window(
            visible,
            minimized,
            is_cloaked,
            has_owner,
            is_tool_or_overlay,
            same_pid,
            &class_name,
            width,
            height,
        ) {
            return 1;
        }

        let mut placement: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
        placement.length = size_of::<WINDOWPLACEMENT>() as u32;
        if unsafe { GetWindowPlacement(hwnd, &mut placement) } == 0 {
            return 1;
        }

        list.push(SavedWindowEntry {
            hwnd: hwnd as isize,
            pid,
            show_cmd: placement.showCmd,
            flags: placement.flags,
            normal_rect: rect_to_arr(placement.rcNormalPosition),
            current_rect: rect_to_arr(current_rect),
        });
        1
    }

    let mut ctx = (self_pid, out);
    unsafe {
        let _ = EnumWindows(
            Some(enum_proc),
            (&mut ctx as *mut (u32, Vec<SavedWindowEntry>)) as LPARAM,
        );
    }
    ctx.1
}

/// 计算最大化窗口跨屏迁移后的目标外框矩形，保留原窗口在 DWM 下的隐形边框外扩量（Win11 通常为 8px），
/// 防止直接按 `rcWork` 裁剪造成边框内缩或最大化状态丢失。
pub fn compute_maximized_migrated_rect(cur_rect: RECT, src_work: RECT, dst_work: RECT) -> RECT {
    let cur_w = (cur_rect.right - cur_rect.left).max(1);
    let cur_h = (cur_rect.bottom - cur_rect.top).max(1);
    let src_w = (src_work.right - src_work.left).max(1);
    let src_h = (src_work.bottom - src_work.top).max(1);
    let pad_x = ((cur_w - src_w).clamp(0, 32)) / 2;
    let pad_y = ((cur_h - src_h).clamp(0, 32)) / 2;
    let dst_w = (dst_work.right - dst_work.left).max(1);
    let dst_h = (dst_work.bottom - dst_work.top).max(1);
    RECT {
        left: dst_work.left - pad_x,
        top: dst_work.top - pad_y,
        right: dst_work.left + dst_w + pad_x,
        bottom: dst_work.top + dst_h + pad_y,
    }
}

fn current_business_foreground_window() -> Option<(isize, u32)> {
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_null() {
        return None;
    }
    if unsafe { IsWindowVisible(fg) } == 0 || unsafe { IsIconic(fg) } != 0 {
        return None;
    }
    let mut pid = 0u32;
    unsafe {
        let _ = GetWindowThreadProcessId(fg, &mut pid);
    }
    if pid == 0 || pid == std::process::id() {
        return None;
    }
    let mut class_buf = [0u16; 128];
    let class_len = unsafe { GetClassNameW(fg, class_buf.as_mut_ptr(), class_buf.len() as i32) };
    let class_name = if class_len > 0 {
        String::from_utf16_lossy(&class_buf[..class_len as usize])
    } else {
        String::new()
    };
    if matches!(
        class_name.as_str(),
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Windows.UI.Core.CoreWindow"
            | "Xaml_WindowedPopupClass"
            | "ControlCenterWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "XamlExplorerHostIslandWindow"
            | "MultitaskingViewFrame"
    ) {
        return None;
    }
    Some((fg as isize, pid))
}

/// 在进入锁屏隐藏主窗口或收起系统弹层之前，快照用户真实正在使用的最前端业务窗口 `(hwnd, pid)`。
/// 若锁屏瞬间前台恰好是 VeilLock 主控窗口，则自动回退记录紧邻其下的最顶层可见业务窗口。
pub fn capture_pre_lock_foreground_window() -> Option<(isize, u32)> {
    current_business_foreground_window().or_else(|| {
        snapshot_migratable_windows()
            .first()
            .map(|w| (w.hwnd, w.pid))
    })
}

/// 零切屏解锁时：若当前前台已经是有效业务窗口（锁屏全程未丢焦点，或远程/AI 已聚焦新应用），不做任何干预以避免任务栏闪烁；
/// 仅当锁屏导致前台落空至桌面/任务栏或 VeilLock 自身隐藏窗口时，无损归还给锁屏前的业务窗口。
pub fn restore_saved_foreground_if_valid(saved: Option<(isize, u32)>) {
    if current_business_foreground_window().is_some() {
        return;
    }
    if let Some((hwnd, pid)) = saved {
        restore_foreground_window(hwnd, pid, &[]);
    }
}

/// 强制将焦点切回指定业务窗口（用于在收起 `Win+L` 竞态弹出的 `SearchHost.exe` 后立即释放沉浸式高段前台占用），返回是否成功聚焦。
pub fn force_restore_foreground_window(saved: Option<(isize, u32)>) -> bool {
    let Some((hwnd, pid)) = saved else {
        return false;
    };
    if hwnd == 0 || pid == 0 {
        return false;
    }
    restore_foreground_window(hwnd, pid, &[]);
    unsafe { GetForegroundWindow() as isize == hwnd }
}

/// 锁屏期间临时将系统内存中的 `ForegroundLockTimeout` 置 `0`（不写注册表，解锁/Drop 时精确还原），
/// 消除物理按下 `Win+L` 后 Windows 默认 200 秒的前台抢占锁，使普通权限的 `cua-driver`（`elevated=0`）在锁屏后可立即 `SetForegroundWindow`。
pub struct ForegroundLockTimeoutGuard {
    prev_timeout_ms: Option<u32>,
}

impl ForegroundLockTimeoutGuard {
    pub fn enter_zero_timeout() -> Self {
        let mut prev: u32 = 0;
        let got = unsafe {
            SystemParametersInfoW(
                SPI_GETFOREGROUNDLOCKTIMEOUT,
                0,
                (&mut prev as *mut u32).cast(),
                0,
            )
        } != 0;
        if !got {
            return Self {
                prev_timeout_ms: None,
            };
        }
        if prev == 0 {
            return Self {
                prev_timeout_ms: None,
            };
        }
        let set_ok =
            unsafe { SystemParametersInfoW(SPI_SETFOREGROUNDLOCKTIMEOUT, 0, null_mut(), 0) } != 0;
        Self {
            prev_timeout_ms: set_ok.then_some(prev),
        }
    }
}

impl Drop for ForegroundLockTimeoutGuard {
    #[allow(clippy::manual_dangling_ptr)]
    fn drop(&mut self) {
        if let Some(prev) = self.prev_timeout_ms.take() {
            unsafe {
                let _ = SystemParametersInfoW(
                    SPI_SETFOREGROUNDLOCKTIMEOUT,
                    0,
                    (prev as usize) as *mut c_void,
                    0,
                );
            }
        }
    }
}

fn migrate_windows_to_virtual(windows: &[SavedWindowEntry], virtual_rect: RECT, dst_work: RECT) {
    for entry in windows {
        let hwnd = entry.hwnd as HWND;
        let still_valid = unsafe { IsWindow(hwnd) } != 0;
        let mut cur_pid = 0u32;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, &mut cur_pid);
        }
        if !is_safe_window_restore_target(still_valid, cur_pid, entry.pid) {
            continue;
        }
        let mut cur_rect = arr_to_rect(entry.current_rect);
        unsafe {
            let _ = GetWindowRect(hwnd, &mut cur_rect);
        }
        // 已在虚拟主屏内的窗口完全跳过
        if rect_center_in_rect(cur_rect, virtual_rect) {
            continue;
        }
        let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        let src_work = if !hmon.is_null()
            && unsafe { GetMonitorInfoW(hmon, (&mut info as *mut MONITORINFOEXW).cast()) } != 0
        {
            info.monitorInfo.rcWork
        } else {
            cur_rect
        };
        let is_zoomed = unsafe { IsZoomed(hwnd) } != 0;
        if is_zoomed {
            let target = compute_maximized_migrated_rect(cur_rect, src_work, dst_work);
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    null_mut(),
                    target.left,
                    target.top,
                    (target.right - target.left).max(1),
                    (target.bottom - target.top).max(1),
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSENDCHANGING | SWP_ASYNCWINDOWPOS,
                );
            }
        } else {
            let target = compute_migrated_rect(cur_rect, src_work, dst_work);
            let same_size = (target.right - target.left) == (cur_rect.right - cur_rect.left)
                && (target.bottom - target.top) == (cur_rect.bottom - cur_rect.top);
            let mut flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
            if same_size {
                flags |= SWP_NOSIZE;
            }
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    null_mut(),
                    target.left,
                    target.top,
                    (target.right - target.left).max(1),
                    (target.bottom - target.top).max(1),
                    flags,
                );
            }
        }
    }
}

/// 按自底向上（`rev()`）顺序无激活还原业务窗口坐标与最大化态（自动排除停靠态虚拟屏）：
/// 严禁对后台窗口调用抢焦点的 `ShowWindow(SW_MAXIMIZE / SW_RESTORE)`，杜绝后台程序反超置顶与任务栏焦点乱跳。
fn restore_windows(windows: &[SavedWindowEntry], excluded_devices: &[String]) {
    let active_monitors = enumerate_active_monitors_filtered(excluded_devices);
    for entry in windows.iter().rev() {
        let hwnd = entry.hwnd as HWND;
        let still_valid = unsafe { IsWindow(hwnd) } != 0;
        let mut cur_pid = 0u32;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, &mut cur_pid);
        }
        if !is_safe_window_restore_target(still_valid, cur_pid, entry.pid) {
            continue;
        }
        if unsafe { IsWindowVisible(hwnd) } == 0 || unsafe { IsIconic(hwnd) } != 0 {
            continue;
        }
        let mut cur_rect = arr_to_rect(entry.current_rect);
        unsafe {
            let _ = GetWindowRect(hwnd, &mut cur_rect);
        }
        let saved_rect = arr_to_rect(entry.current_rect);
        let was_maximized = entry.show_cmd == SW_SHOWMAXIMIZED as u32;
        let cur_zoomed = unsafe { IsZoomed(hwnd) } != 0;

        let target_mon = active_monitors
            .iter()
            .find(|(rc, _, _)| rect_center_in_rect(saved_rect, *rc))
            .or_else(|| active_monitors.iter().find(|(_, _, primary)| *primary))
            .or_else(|| active_monitors.first());

        if let Some((_, mon_work, _)) = target_mon {
            if was_maximized {
                if cur_zoomed {
                    if rect_eq_tol(cur_rect, saved_rect, 1) {
                        continue;
                    }
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            null_mut(),
                            saved_rect.left,
                            saved_rect.top,
                            (saved_rect.right - saved_rect.left).max(1),
                            (saved_rect.bottom - saved_rect.top).max(1),
                            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSENDCHANGING | SWP_ASYNCWINDOWPOS,
                        );
                    }
                } else {
                    // 仅当系统断屏撤离剥离了 WS_MAXIMIZE 时：先移回目标显示器工作区再异步恢复最大化 placement
                    let normal_on_mon =
                        clamp_rect_into_work_area(arr_to_rect(entry.normal_rect), *mon_work);
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            null_mut(),
                            normal_on_mon.left,
                            normal_on_mon.top,
                            (normal_on_mon.right - normal_on_mon.left).max(1),
                            (normal_on_mon.bottom - normal_on_mon.top).max(1),
                            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                        );
                        let wp = WINDOWPLACEMENT {
                            length: size_of::<WINDOWPLACEMENT>() as u32,
                            flags: entry.flags | WPF_ASYNCWINDOWPLACEMENT,
                            showCmd: SW_SHOWMAXIMIZED as u32,
                            ptMinPosition: windows_sys::Win32::Foundation::POINT { x: -1, y: -1 },
                            ptMaxPosition: windows_sys::Win32::Foundation::POINT {
                                x: mon_work.left,
                                y: mon_work.top,
                            },
                            rcNormalPosition: arr_to_rect(entry.normal_rect),
                        };
                        let _ = SetWindowPlacement(hwnd, &wp);
                    }
                }
            } else {
                let target = clamp_rect_into_work_area(saved_rect, *mon_work);
                if !cur_zoomed && rect_eq_tol(cur_rect, target, 1) {
                    continue;
                }
                unsafe {
                    if cur_zoomed {
                        // 用 SW_SHOWNOACTIVATE 退出最大化态而不抢占焦点或改写 Z 序
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    }
                    let _ = SetWindowPos(
                        hwnd,
                        null_mut(),
                        target.left,
                        target.top,
                        (target.right - target.left).max(1),
                        (target.bottom - target.top).max(1),
                        SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                    );
                }
            }
        }
    }
}

/// 校验并恢复锁屏前的顶层业务窗口相对 Z 序栈（`windows[0]` 在最顶层，依次向下排列）；
/// 若当前相对顺序已一致则零系统调用跳过，避免触发无谓的窗口重排。
fn restore_window_z_order(windows: &[SavedWindowEntry]) {
    let mut expected: Vec<HWND> = Vec::with_capacity(windows.len());
    for entry in windows {
        let hwnd = entry.hwnd as HWND;
        let still_valid = unsafe { IsWindow(hwnd) } != 0;
        let mut cur_pid = 0u32;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, &mut cur_pid);
        }
        if is_safe_window_restore_target(still_valid, cur_pid, entry.pid)
            && unsafe { IsWindowVisible(hwnd) } != 0
            && unsafe { IsIconic(hwnd) } == 0
        {
            expected.push(hwnd);
        }
    }
    if expected.len() < 2 {
        return;
    }

    unsafe extern "system" fn collect_order(hwnd: HWND, l_param: LPARAM) -> i32 {
        let (expected, actual) = unsafe { &mut *(l_param as *mut (Vec<isize>, Vec<isize>)) };
        let raw = hwnd as isize;
        if expected.contains(&raw) {
            actual.push(raw);
        }
        1
    }
    let exp_raw: Vec<isize> = expected.iter().map(|&h| h as isize).collect();
    let mut ctx = (exp_raw.clone(), Vec::with_capacity(exp_raw.len()));
    unsafe {
        let _ = EnumWindows(
            Some(collect_order),
            (&mut ctx as *mut (Vec<isize>, Vec<isize>)) as LPARAM,
        );
    }
    if ctx.1 == exp_raw {
        return;
    }

    unsafe {
        let mut hdwp = BeginDeferWindowPos(expected.len() as i32);
        if hdwp.is_null() {
            return;
        }
        for pair in expected.windows(2) {
            hdwp = DeferWindowPos(
                hdwp,
                pair[1],
                pair[0],
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            if hdwp.is_null() {
                return;
            }
        }
        let _ = EndDeferWindowPos(hdwp);
    }
    crate::diag::log(&format!(
        "vdd_restore z_order repaired count={}",
        expected.len()
    ));
}

fn restore_foreground_window(
    saved_fg_hwnd: isize,
    saved_fg_pid: u32,
    windows: &[SavedWindowEntry],
) {
    let is_usable = |raw_hwnd: isize, expected_pid: u32| -> Option<HWND> {
        if raw_hwnd == 0 || expected_pid == 0 {
            return None;
        }
        let hwnd = raw_hwnd as HWND;
        let still_valid = unsafe { IsWindow(hwnd) } != 0;
        let mut cur_pid = 0u32;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, &mut cur_pid);
        }
        if is_safe_window_restore_target(still_valid, cur_pid, expected_pid)
            && unsafe { IsWindowVisible(hwnd) } != 0
            && unsafe { IsIconic(hwnd) } == 0
        {
            Some(hwnd)
        } else {
            None
        }
    };

    let target = is_usable(saved_fg_hwnd, saved_fg_pid)
        .or_else(|| windows.iter().find_map(|w| is_usable(w.hwnd, w.pid)));
    let Some(target_hwnd) = target else {
        return;
    };

    let cur_fg = unsafe { GetForegroundWindow() };
    if cur_fg == target_hwnd {
        return;
    }

    unsafe {
        let _ = BringWindowToTop(target_hwnd);
        if SetForegroundWindow(target_hwnd) == 0 || GetForegroundWindow() != target_hwnd {
            let self_tid = GetCurrentThreadId();
            let fg_tid = if !cur_fg.is_null() {
                GetWindowThreadProcessId(cur_fg, null_mut())
            } else {
                0
            };
            if fg_tid != 0 && fg_tid != self_tid {
                let attached = AttachThreadInput(self_tid, fg_tid, 1) != 0;
                let _ = BringWindowToTop(target_hwnd);
                let _ = SetForegroundWindow(target_hwnd);
                if attached {
                    let _ = AttachThreadInput(self_tid, fg_tid, 0);
                }
            }
        }
    }
    let final_fg = unsafe { GetForegroundWindow() };
    crate::diag::log(&format!(
        "vdd_restore foreground target=0x{:X} prev=0x{:X} final=0x{:X}",
        target_hwnd as usize, cur_fg as usize, final_fg as usize
    ));
}

/// 兜底回收：把解锁后（含锁屏期间新开或误入停靠态虚拟屏）落在物理屏之外的窗口拉回主物理屏工作区。
fn rescue_offscreen_windows(excluded_devices: &[String]) {
    let active_monitors = enumerate_active_monitors_filtered(excluded_devices);
    let Some((_, primary_work, _)) = active_monitors
        .iter()
        .find(|(_, _, is_primary)| *is_primary)
        .or_else(|| active_monitors.first())
    else {
        return;
    };
    let mon_rects: Vec<RECT> = active_monitors.iter().map(|(rc, _, _)| *rc).collect();
    let current_windows = snapshot_migratable_windows();
    for entry in current_windows {
        let cur_rect = arr_to_rect(entry.current_rect);
        if is_window_center_on_any_monitor(cur_rect, &mon_rects) {
            continue;
        }
        let hwnd = entry.hwnd as HWND;
        let was_maximized = entry.show_cmd == SW_SHOWMAXIMIZED as u32;
        unsafe {
            if was_maximized {
                let target =
                    compute_maximized_migrated_rect(cur_rect, *primary_work, *primary_work);
                let _ = SetWindowPos(
                    hwnd,
                    null_mut(),
                    target.left,
                    target.top,
                    (target.right - target.left).max(1),
                    (target.bottom - target.top).max(1),
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSENDCHANGING | SWP_ASYNCWINDOWPOS,
                );
            } else {
                let target = clamp_rect_into_work_area(cur_rect, *primary_work);
                let _ = SetWindowPos(
                    hwnd,
                    null_mut(),
                    target.left,
                    target.top,
                    (target.right - target.left).max(1),
                    (target.bottom - target.top).max(1),
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_positions_preserve_non_overlapping_physical_and_tile_overlapping() {
        // 1. 主屏 (0,0) 与虚拟屏重叠 -> 移到右侧 (1920,0)；左侧竖屏 (-1080,-487) 无重叠 -> 保持原位不动
        let (virt_pos, phys_pos) = compute_extended_positions(
            (1920, 1080),
            &[
                MonitorRectPlan {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                MonitorRectPlan {
                    x: -1080,
                    y: -487,
                    width: 1080,
                    height: 1920,
                },
            ],
        );
        assert_eq!((virt_pos.x, virt_pos.y), (0, 0));
        let coords: Vec<(i32, i32)> = phys_pos.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(coords, vec![(1920, 0), (-1080, -487)]);

        // 2. 右侧横屏 (1920,0) 虽不与虚拟屏重叠，但被前移后的原主屏占据 -> 顺序保留/平铺不重叠
        let (virt_pos2, phys_pos2) = compute_extended_positions(
            (1920, 1080),
            &[
                MonitorRectPlan {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                MonitorRectPlan {
                    x: 1920,
                    y: 0,
                    width: 1080,
                    height: 1920,
                },
            ],
        );
        assert_eq!((virt_pos2.x, virt_pos2.y), (0, 0));
        let coords2: Vec<(i32, i32)> = phys_pos2.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(coords2, vec![(3000, 0), (1920, 0)]);

        // 3. 竖屏旋转 90°/270° 时先按旋转交换宽高，避免左侧竖屏 (-1080,-487) 被误判为 1920x1080 重叠而遭搬移
        assert_eq!(
            rotated_monitor_size(1920, 1080, DISPLAYCONFIG_ROTATION_ROTATE90),
            (1080, 1920)
        );
        assert_eq!(
            rotated_monitor_size(1920, 1080, DISPLAYCONFIG_ROTATION_ROTATE270),
            (1080, 1920)
        );
        assert_eq!(rotated_monitor_size(1920, 1080, 1), (1920, 1080));
        let (rot_w, rot_h) = rotated_monitor_size(1920, 1080, DISPLAYCONFIG_ROTATION_ROTATE90);
        let (_, phys_pos3) = compute_extended_positions(
            (1920, 1080),
            &[
                MonitorRectPlan {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                MonitorRectPlan {
                    x: -1080,
                    y: -487,
                    width: rot_w,
                    height: rot_h,
                },
            ],
        );
        let coords3: Vec<(i32, i32)> = phys_pos3.iter().map(|p| (p.x, p.y)).collect();
        assert_eq!(coords3, vec![(1920, 0), (-1080, -487)]);
    }

    #[test]
    fn parked_virtual_position_has_zero_overlap_and_exact_1px_corner_adjacency() {
        let phys = [
            MonitorRectPlan {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            MonitorRectPlan {
                x: -1080,
                y: -487,
                width: 1080,
                height: 1920,
            },
        ];
        let park = compute_parked_virtual_position((1920, 1080), &phys);
        assert_eq!((park.x, park.y), (-3000, -1566));
        let park_rc = RECT {
            left: park.x,
            top: park.y,
            right: park.x + 1920,
            bottom: park.y + 1080,
        };
        for p in &phys {
            let prc = RECT {
                left: p.x,
                top: p.y,
                right: p.x + p.width,
                bottom: p.y + p.height,
            };
            assert!(!rects_overlap_i32(park_rc, prc));
        }
        // 与最左显示器 DISPLAY2 (-1080, -487) 恰好在 x=-1080 共享 1px (y=-487)
        assert_eq!(park_rc.right, -1080);
        assert_eq!(park_rc.bottom - (-487), 1);

        // 单显示器场景：(0,0,1920x1080) -> (-1920, -1079)，保留右上 [X]、右下托盘和左下开始菜单边界
        let single_park = compute_parked_virtual_position((1920, 1080), &phys[..1]);
        assert_eq!((single_park.x, single_park.y), (-1920, -1079));
    }

    #[test]
    fn migrated_rect_clamps_window_into_virtual_work_area() {
        let src_work = RECT {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1040,
        };
        let dst_work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        // 正常窗口平移保持相对位置与大小
        let moved = compute_migrated_rect(
            RECT {
                left: 2020,
                top: 100,
                right: 3020,
                bottom: 700,
            },
            src_work,
            dst_work,
        );
        assert_eq!(rect_to_arr(moved), [100, 100, 1100, 700]);

        // 超大窗口按目标工作区收束
        let shrunk = compute_migrated_rect(
            RECT {
                left: 1920,
                top: 0,
                right: 4500,
                bottom: 1900,
            },
            src_work,
            dst_work,
        );
        assert_eq!(rect_to_arr(shrunk), rect_to_arr(dst_work));
    }

    #[test]
    fn window_migration_filter_and_pid_guard_behave_safely() {
        assert!(should_migrate_window(
            true,
            false,
            false,
            false,
            false,
            false,
            "Chrome_WidgetWin_1",
            1280,
            720
        ));
        assert!(!should_migrate_window(
            true,
            true,
            false,
            false,
            false,
            false,
            "Chrome_WidgetWin_1",
            1280,
            720
        ));
        assert!(!should_migrate_window(
            true,
            false,
            false,
            false,
            false,
            true,
            "VeilLock_MainWindowClass",
            680,
            552
        ));
        assert!(!should_migrate_window(
            true,
            false,
            false,
            false,
            false,
            false,
            "Shell_SecondaryTrayWnd",
            1920,
            48
        ));
        assert!(should_migrate_window(
            true,
            false,
            false,
            false,
            false,
            false,
            "ApplicationFrameWindow",
            1200,
            800
        ));
        assert!(!should_migrate_window(
            true,
            false,
            false,
            false,
            true,
            false,
            "Chrome_WidgetWin_1",
            300,
            200
        ));

        assert!(is_safe_window_restore_target(true, 4242, 4242));
        assert!(!is_safe_window_restore_target(false, 4242, 4242));
        assert!(!is_safe_window_restore_target(true, 9999, 4242));
        assert!(!is_safe_window_restore_target(true, 0, 0));
    }

    #[test]
    fn recovery_data_roundtrip_and_corruption_rejected() {
        let mut path: DISPLAYCONFIG_PATH_INFO = unsafe { std::mem::zeroed() };
        path.flags = DISPLAYCONFIG_PATH_ACTIVE;
        let mut mode: DISPLAYCONFIG_MODE_INFO = unsafe { std::mem::zeroed() };
        mode.infoType = DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE;

        let data = DisplayRecoveryData {
            paths: vec![path],
            modes: vec![mode],
            windows: vec![SavedWindowEntry {
                hwnd: 0x12345,
                pid: 888,
                show_cmd: SW_SHOWMAXIMIZED as u32,
                flags: 0,
                normal_rect: [-100, 50, 900, 650],
                current_rect: [-8, -8, 1928, 1040],
            }],
            primary_device: Some(r"\\.\DISPLAY1".to_string()),
            disconnect_vdd_on_restore: true,
            restore_client_animation: true,
            restore_min_animate: true,
            foreground_hwnd: 0x12345,
            foreground_pid: 888,
        };

        let text = serialize_recovery_data(&data);
        let parsed = parse_recovery_data(&text).expect("roundtrip should succeed");
        assert_eq!(parsed.paths.len(), 1);
        assert_eq!(parsed.paths[0].flags, DISPLAYCONFIG_PATH_ACTIVE);
        assert_eq!(parsed.modes.len(), 1);
        assert_eq!(
            parsed.modes[0].infoType,
            DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
        );
        assert_eq!(parsed.primary_device.as_deref(), Some(r"\\.\DISPLAY1"));
        assert!(parsed.disconnect_vdd_on_restore);
        assert!(parsed.restore_client_animation);
        assert!(parsed.restore_min_animate);
        assert_eq!(parsed.foreground_hwnd, 0x12345);
        assert_eq!(parsed.foreground_pid, 888);
        assert_eq!(parsed.windows, data.windows);

        // 验证最大化窗口迁移保留 DWM 隐形边框外扩量 (-8px)
        let max_migrated = compute_maximized_migrated_rect(
            RECT {
                left: 1912,
                top: -8,
                right: 3848,
                bottom: 1040,
            },
            RECT {
                left: 1920,
                top: 0,
                right: 3840,
                bottom: 1032,
            },
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1032,
            },
        );
        assert_eq!(rect_to_arr(max_migrated), [-8, -8, 1928, 1040]);

        // 向后兼容旧版不含新增字段的恢复文件
        let legacy_text = text
            .replace("restore_client_animation=true\n", "")
            .replace("restore_min_animate=true\n", "")
            .replace("foreground_hwnd=74565\n", "")
            .replace("foreground_pid=888\n", "");
        let legacy_parsed =
            parse_recovery_data(&legacy_text).expect("legacy recovery format should parse");
        assert!(!legacy_parsed.restore_client_animation);
        assert!(!legacy_parsed.restore_min_animate);
        assert_eq!(legacy_parsed.foreground_hwnd, 0);
        assert_eq!(legacy_parsed.foreground_pid, 0);

        assert!(parse_recovery_data("").is_err());
        assert!(parse_recovery_data("WRONG_MAGIC\n").is_err());
    }

    #[test]
    fn center_in_rect_and_offscreen_detection_work_for_maximized_and_multi_monitor() {
        let virt = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let phys_left = RECT {
            left: -1080,
            top: -487,
            right: 0,
            bottom: 1433,
        };
        // 最大化窗口含 (-8,-8) 边框，中心仍在主屏内，应跳过迁移
        assert!(rect_center_in_rect(
            RECT {
                left: -8,
                top: -8,
                right: 1928,
                bottom: 1040,
            },
            virt
        ));
        // 停留在旧虚拟屏 (1920, 0) 的窗口中心不在物理双屏内，应被兜底收回
        let trapped_on_vdd = RECT {
            left: 2000,
            top: 100,
            right: 3200,
            bottom: 900,
        };
        assert!(!is_window_center_on_any_monitor(
            trapped_on_vdd,
            &[virt, phys_left]
        ));
        assert!(is_window_center_on_any_monitor(
            RECT {
                left: -900,
                top: 0,
                right: -100,
                bottom: 800,
            },
            &[virt, phys_left]
        ));

        // 钳制工具应保留原本尺寸且不误减负坐标工作区原点
        let clamped_portrait = clamp_rect_into_work_area(
            RECT {
                left: 100,
                top: 100,
                right: 900,
                bottom: 700,
            },
            phys_left,
        );
        assert_eq!(rect_to_arr(clamped_portrait), [-800, 100, 0, 700]);
    }
}
