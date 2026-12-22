//! 真机 Win32 自检模块：
//! 实际创建一个特征色底层窗口 + 与隐私锁屏同规格的全黑遮罩窗口，现场验证：
//! 1. SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) 是否成功；
//! 2. 真实桌面截屏（BitBlt）是否穿透遮罩拍到底层窗口像素（而非黑块）；
//! 3. 鼠标命中测试（WindowFromPoint）是否穿透遮罩命中底层窗口；
//! 4. 显示遮罩后是否保持不抢占前台窗口焦点。

use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush, DeleteDC,
    DeleteObject, EndPaint, FillRect, GetDC, GetMonitorInfoW, GetPixel, MONITOR_DEFAULTTOPRIMARY,
    MONITORINFO, MonitorFromPoint, ReleaseDC, SRCCOPY, SelectObject, UpdateWindow,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    HTTRANSPARENT, HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, MSG, PM_REMOVE, PeekMessageW,
    RegisterClassExW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowPos, ShowWindow,
    TranslateMessage, WDA_EXCLUDEFROMCAPTURE, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::win_util::to_wide;

const PROBE_TARGET_CLASS: &str = "PrivacyCuaLock_SelfTestTarget";
const PROBE_OVERLAY_CLASS: &str = "PrivacyCuaLock_SelfTestOverlay";
const PROBE_SIZE_PX: i32 = 4;
const PROBE_INITIAL_SETTLE: Duration = Duration::from_millis(32);
const PROBE_MAX_WAIT: Duration = Duration::from_millis(250);
const PROBE_POLL_INTERVAL: Duration = Duration::from_millis(15);
const OVERLAY_RGB: (u8, u8, u8) = (0x0A, 0x0C, 0x10);
const FALLBACK_TARGET_RGB: (u8, u8, u8) = (0x18, 0xC8, 0x64);

static ACTIVE_TARGET_COLOR: AtomicU32 = AtomicU32::new(0);
static PROBE_CLASSES_REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();

#[derive(Debug, Clone)]
pub struct SelfTestReport {
    pub affinity_supported: bool,
    pub capture_sees_underlying: bool,
    pub click_through_ok: bool,
    pub no_focus_steal_ok: bool,
    pub captured_rgb: (u8, u8, u8),
    pub expected_rgb: (u8, u8, u8),
    pub detail: String,
}

impl SelfTestReport {
    pub fn all_passed(&self) -> bool {
        self.affinity_supported
            && self.capture_sees_underlying
            && self.click_through_ok
            && self.no_focus_steal_ok
    }

    pub fn summary_text(&self) -> String {
        if self.all_passed() {
            return "自检通过：当前 Windows 环境支持隐私遮罩对 AI 截屏隐形与点击穿透。".to_string();
        }
        let mut issues = Vec::new();
        if !self.affinity_supported {
            issues.push("· WDA_EXCLUDEFROMCAPTURE 截屏排除：失败".to_string());
        }
        if !self.capture_sees_underlying {
            issues.push(format!(
                "· 截屏穿透验证（应拍到底层窗口颜色）：失败（实测 RGB({},{},{})，预期 RGB({},{},{})）",
                self.captured_rgb.0,
                self.captured_rgb.1,
                self.captured_rgb.2,
                self.expected_rgb.0,
                self.expected_rgb.1,
                self.expected_rgb.2,
            ));
        }
        if !self.click_through_ok {
            issues.push("· 鼠标点击穿透验证（WindowFromPoint）：失败".to_string());
        }
        if !self.no_focus_steal_ok {
            issues.push("· 遮罩不抢前台焦点：失败".to_string());
        }
        format!(
            "自检未通过，发现以下问题：\n\n{}\n\n说明：{}",
            issues.join("\n"),
            self.detail,
        )
    }
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

fn unpack_rgb(c: COLORREF) -> (u8, u8, u8) {
    (
        (c & 0xFF) as u8,
        ((c >> 8) & 0xFF) as u8,
        ((c >> 16) & 0xFF) as u8,
    )
}

fn color_close_within(actual: (u8, u8, u8), expected: (u8, u8, u8), tolerance: u8) -> bool {
    actual.0.abs_diff(expected.0) <= tolerance
        && actual.1.abs_diff(expected.1) <= tolerance
        && actual.2.abs_diff(expected.2) <= tolerance
}

fn color_close(actual: (u8, u8, u8), expected: (u8, u8, u8)) -> bool {
    color_close_within(actual, expected, 12)
}

/// 选取既远离遮罩色又远离原桌面背景色的探测色，优先使用柔和中性色以降低视觉干扰，避免背景同色误判。
fn choose_probe_target_rgb(
    background_rgb: (u8, u8, u8),
    overlay_rgb: (u8, u8, u8),
) -> (u8, u8, u8) {
    const CANDIDATES: [(u8, u8, u8); 4] = [
        (0xE8, 0xEC, 0xF2),
        (0x4A, 0x6F, 0xA5),
        (0xB8, 0x9C, 0x72),
        FALLBACK_TARGET_RGB,
    ];
    CANDIDATES
        .into_iter()
        .find(|&c| {
            !color_close_within(c, overlay_rgb, 36) && !color_close_within(c, background_rgb, 36)
        })
        .unwrap_or(FALLBACK_TARGET_RGB)
}

fn ensure_probe_classes() -> Result<(), String> {
    PROBE_CLASSES_REGISTERED
        .get_or_init(|| {
            let hinstance = unsafe { GetModuleHandleW(null()) };
            let target_cls = to_wide(PROBE_TARGET_CLASS);
            let wc_target = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(probe_target_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: target_cls.as_ptr(),
                hIconSm: null_mut(),
            };
            if unsafe { RegisterClassExW(&wc_target) } == 0 {
                return Err("注册自检底层窗口类失败".to_string());
            }

            let overlay_cls = to_wide(PROBE_OVERLAY_CLASS);
            let wc_overlay = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(probe_overlay_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: overlay_cls.as_ptr(),
                hIconSm: null_mut(),
            };
            if unsafe { RegisterClassExW(&wc_overlay) } == 0 {
                return Err("注册自检遮罩窗口类失败".to_string());
            }
            Ok(())
        })
        .clone()
}

pub fn run_live_capture_and_clickthrough_self_test() -> Result<SelfTestReport, String> {
    ensure_probe_classes()?;

    let hinstance = unsafe { GetModuleHandleW(null()) };
    let target_cls = to_wide(PROBE_TARGET_CLASS);
    let overlay_cls = to_wide(PROBE_OVERLAY_CLASS);
    let empty = to_wide("");

    // 探测窗口仅 4×4 物理像素并放在主屏工作区左上角，避免在主界面中央闪现大块色块
    let size = PROBE_SIZE_PX;
    let (x, y) = primary_work_corner_origin();
    let center = POINT {
        x: x + size / 2,
        y: y + size / 2,
    };

    let bg_rgb = capture_screen_pixel(center.x, center.y)?;
    let target_rgb = choose_probe_target_rgb(bg_rgb, OVERLAY_RGB);
    ACTIVE_TARGET_COLOR.store(
        rgb(target_rgb.0, target_rgb.1, target_rgb.2),
        Ordering::Release,
    );

    // 1. 创建底层特征色测试窗口（置顶但不抢焦点，防止被其他普通应用挡住导致误判）
    let target_hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            target_cls.as_ptr(),
            empty.as_ptr(),
            WS_POPUP,
            x,
            y,
            size,
            size,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        )
    };
    if target_hwnd.is_null() {
        return Err("创建自检底层窗口失败".to_string());
    }

    // 2. 创建与隐私遮罩完全同规格的纯黑遮罩窗口，压在底层测试窗口正上方
    let overlay_hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            overlay_cls.as_ptr(),
            empty.as_ptr(),
            WS_POPUP,
            x,
            y,
            size,
            size,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        )
    };
    if overlay_hwnd.is_null() {
        unsafe {
            let _ = DestroyWindow(target_hwnd);
        }
        return Err("创建自检遮罩窗口失败".to_string());
    }

    unsafe {
        SetLayeredWindowAttributes(overlay_hwnd, 0, 255, LWA_ALPHA);
    }
    let affinity_supported =
        unsafe { SetWindowDisplayAffinity(overlay_hwnd, WDA_EXCLUDEFROMCAPTURE) != 0 };

    unsafe {
        ShowWindow(target_hwnd, SW_SHOWNOACTIVATE);
        SetWindowPos(
            target_hwnd,
            HWND_TOPMOST,
            x,
            y,
            size,
            size,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        let _ = UpdateWindow(target_hwnd);
        ShowWindow(overlay_hwnd, SW_SHOWNOACTIVATE);
        SetWindowPos(
            overlay_hwnd,
            HWND_TOPMOST,
            x,
            y,
            size,
            size,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        let _ = UpdateWindow(overlay_hwnd);
    }

    // 先等待约 2 帧让 DWM 同时合成底层与遮罩窗口（避免遮罩尚未呈现导致假阳性），再轮询校验并尽快销毁
    pump_messages_for(PROBE_INITIAL_SETTLE);
    let deadline = Instant::now() + PROBE_MAX_WAIT;
    let mut captured_rgb = capture_screen_pixel(center.x, center.y)?;
    let mut hit_hwnd =
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::WindowFromPoint(center) };
    let mut fg_hwnd = unsafe { GetForegroundWindow() };
    loop {
        let capture_ok = color_close(captured_rgb, target_rgb);
        let click_ok = hit_hwnd == target_hwnd;
        let focus_ok = fg_hwnd != overlay_hwnd && fg_hwnd != target_hwnd;
        if (affinity_supported && capture_ok && click_ok && focus_ok) || Instant::now() >= deadline
        {
            break;
        }
        pump_messages_for(PROBE_POLL_INTERVAL);
        captured_rgb = capture_screen_pixel(center.x, center.y)?;
        hit_hwnd = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::WindowFromPoint(center) };
        fg_hwnd = unsafe { GetForegroundWindow() };
    }

    unsafe {
        let _ = DestroyWindow(overlay_hwnd);
        let _ = DestroyWindow(target_hwnd);
    }
    pump_messages_for(Duration::from_millis(10));

    let capture_sees_underlying = color_close(captured_rgb, target_rgb);
    let click_through_ok = hit_hwnd == target_hwnd;
    let no_focus_steal_ok = fg_hwnd != overlay_hwnd && fg_hwnd != target_hwnd;

    let detail = if capture_sees_underlying && click_through_ok && affinity_supported {
        "肉眼可见的纯黑遮罩已被 Windows DWM 从截屏中排除，且鼠标命中穿透到底层窗口。".to_string()
    } else if !affinity_supported {
        "当前 Windows 系统版本可能低于 10 2004，不支持 WDA_EXCLUDEFROMCAPTURE。".to_string()
    } else if !capture_sees_underlying {
        "截屏未透出底层窗口颜色（可能处于无桌面会话/RDP 断开/特殊显卡合成环境，建议改用虚拟显示器方案）。"
            .to_string()
    } else {
        "点击穿透或焦点行为未达预期，请检查当前窗口权限与桌面环境。".to_string()
    };

    Ok(SelfTestReport {
        affinity_supported,
        capture_sees_underlying,
        click_through_ok,
        no_focus_steal_ok,
        captured_rgb,
        expected_rgb: target_rgb,
        detail,
    })
}

fn pump_messages_for(duration: Duration) {
    let deadline = Instant::now() + duration;
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while Instant::now() < deadline {
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn capture_screen_pixel(x: i32, y: i32) -> Result<(u8, u8, u8), String> {
    unsafe {
        let screen_dc = GetDC(null_mut());
        if screen_dc.is_null() {
            return Err("GetDC(NULL) 失败，当前可能没有活动的交互式桌面".to_string());
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        let bmp = CreateCompatibleBitmap(screen_dc, 1, 1);
        if mem_dc.is_null() || bmp.is_null() {
            if !bmp.is_null() {
                DeleteObject(bmp);
            }
            if !mem_dc.is_null() {
                DeleteDC(mem_dc);
            }
            ReleaseDC(null_mut(), screen_dc);
            return Err("创建截屏内存位图失败".to_string());
        }

        let old = SelectObject(mem_dc, bmp);
        let blt_ok = BitBlt(mem_dc, 0, 0, 1, 1, screen_dc, x, y, SRCCOPY);
        let pixel = GetPixel(mem_dc, 0, 0);
        SelectObject(mem_dc, old);
        DeleteObject(bmp);
        DeleteDC(mem_dc);
        ReleaseDC(null_mut(), screen_dc);

        if blt_ok == 0 {
            return Err("BitBlt 截屏失败".to_string());
        }
        Ok(unpack_rgb(pixel))
    }
}

unsafe extern "system" fn probe_target_wnd_proc(
    hwnd: HWND,
    msg: u32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    if msg == WM_PAINT {
        let color = ACTIVE_TARGET_COLOR.load(Ordering::Acquire);
        paint_solid_window(hwnd, color);
        return 0;
    }
    if msg == WM_MOUSEACTIVATE {
        return MA_NOACTIVATE as LRESULT;
    }
    unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
}

unsafe extern "system" fn probe_overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_PAINT => {
            paint_solid_window(hwnd, rgb(OVERLAY_RGB.0, OVERLAY_RGB.1, OVERLAY_RGB.2));
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) },
    }
}

fn primary_work_corner_origin() -> (i32, i32) {
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT {
                left: 0,
                top: 0,
                right: 1280,
                bottom: 720,
            },
            rcWork: RECT {
                left: 0,
                top: 0,
                right: 1280,
                bottom: 720,
            },
            dwFlags: 0,
        };
        if !monitor.is_null() && GetMonitorInfoW(monitor, &mut info) != 0 {
            return (info.rcWork.left, info.rcWork.top);
        }
    }
    (0, 0)
}

fn paint_solid_window(hwnd: HWND, color: COLORREF) {
    unsafe {
        let mut ps: windows_sys::Win32::Graphics::Gdi::PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        if !hdc.is_null() {
            let brush = CreateSolidBrush(color);
            FillRect(hdc, &ps.rcPaint, brush);
            DeleteObject(brush);
            EndPaint(hwnd, &ps);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_text_is_concise_on_pass_and_lists_only_failed_checks() {
        let passed = SelfTestReport {
            affinity_supported: true,
            capture_sees_underlying: true,
            click_through_ok: true,
            no_focus_steal_ok: true,
            captured_rgb: (232, 236, 242),
            expected_rgb: (232, 236, 242),
            detail: "ok".to_string(),
        };
        let pass_txt = passed.summary_text();
        assert!(pass_txt.contains("自检通过"));
        assert!(!pass_txt.contains("RGB("));
        assert!(!pass_txt.contains("WindowFromPoint"));
        assert!(!pass_txt.contains("说明："));

        let failed = SelfTestReport {
            affinity_supported: true,
            capture_sees_underlying: false,
            click_through_ok: true,
            no_focus_steal_ok: false,
            captured_rgb: (10, 12, 16),
            expected_rgb: (232, 236, 242),
            detail: "截屏未透出".to_string(),
        };
        let fail_txt = failed.summary_text();
        assert!(fail_txt.contains("自检未通过"));
        assert!(fail_txt.contains("截屏穿透验证"));
        assert!(fail_txt.contains("RGB(10,12,16)"));
        assert!(fail_txt.contains("遮罩不抢前台焦点"));
        assert!(!fail_txt.contains("WDA_EXCLUDEFROMCAPTURE"));
        assert!(!fail_txt.contains("WindowFromPoint"));
        assert!(fail_txt.contains("说明：截屏未透出"));
    }

    #[test]
    fn choose_probe_target_rgb_avoids_background_and_overlay() {
        let dark_bg = (0x0A, 0x0C, 0x10);
        let white_bg = (0xF5, 0xF7, 0xFA);
        assert_eq!(
            choose_probe_target_rgb(dark_bg, OVERLAY_RGB),
            (0xE8, 0xEC, 0xF2)
        );
        let picked_on_white = choose_probe_target_rgb(white_bg, OVERLAY_RGB);
        assert!(!color_close_within(picked_on_white, OVERLAY_RGB, 36));
        assert!(!color_close_within(picked_on_white, white_bg, 36));
    }

    #[test]
    fn live_windows_overlay_capture_exclusion_and_click_through() {
        crate::win_util::enable_dpi_awareness();
        let report = run_live_capture_and_clickthrough_self_test()
            .expect("live Windows self-test should execute");
        println!("{}", report.summary_text());
        assert!(
            report.affinity_supported,
            "WDA_EXCLUDEFROMCAPTURE must succeed on Windows 10 2004+"
        );
        assert!(
            report.capture_sees_underlying,
            "BitBlt capture should see underlying target color {:?}, got {:?}",
            report.expected_rgb, report.captured_rgb
        );
        assert!(
            report.click_through_ok,
            "WindowFromPoint must pass through privacy overlay to underlying window"
        );
        assert!(
            report.no_focus_steal_ok,
            "Overlay must not steal foreground focus"
        );
    }
}
