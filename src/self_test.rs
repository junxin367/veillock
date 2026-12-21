//! 真机 Win32 自检模块：
//! 实际创建一个特征色底层窗口 + 与隐私锁屏同规格的全黑遮罩窗口，现场验证：
//! 1. SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) 是否成功；
//! 2. 真实桌面截屏（BitBlt）是否穿透遮罩拍到底层窗口像素（而非黑块）；
//! 3. 鼠标命中测试（WindowFromPoint）是否穿透遮罩命中底层窗口；
//! 4. 显示遮罩后是否保持不抢占前台窗口焦点。

use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush, DeleteDC,
    DeleteObject, EndPaint, FillRect, GetDC, GetMonitorInfoW, GetPixel, MONITOR_DEFAULTTOPRIMARY,
    MONITORINFO, MonitorFromPoint, ReleaseDC, SRCCOPY, SelectObject,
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
const TARGET_RGB: (u8, u8, u8) = (0x18, 0xC8, 0x64);
const OVERLAY_RGB: (u8, u8, u8) = (0x0A, 0x0C, 0x10);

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
        let status = if self.all_passed() {
            "自检全部通过：当前 Windows 环境支持隐私遮罩对 AI 截屏隐形与点击穿透。"
        } else {
            "自检发现兼容性异常：请查看下方明细。"
        };
        format!(
            "{status}\n\n\
             1. WDA_EXCLUDEFROMCAPTURE 截屏排除：{}\n\
             2. 截屏穿透验证（应拍到底层窗口颜色）：{}（实测 RGB({},{},{})，预期 RGB({},{},{})）\n\
             3. 鼠标点击穿透验证（WindowFromPoint）：{}\n\
             4. 遮罩不抢前台焦点：{}\n\n\
             说明：{}",
            yes_no(self.affinity_supported),
            yes_no(self.capture_sees_underlying),
            self.captured_rgb.0,
            self.captured_rgb.1,
            self.captured_rgb.2,
            self.expected_rgb.0,
            self.expected_rgb.1,
            self.expected_rgb.2,
            yes_no(self.click_through_ok),
            yes_no(self.no_focus_steal_ok),
            self.detail,
        )
    }
}

fn yes_no(ok: bool) -> &'static str {
    if ok { "通过" } else { "失败" }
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

fn color_close(actual: (u8, u8, u8), expected: (u8, u8, u8)) -> bool {
    actual.0.abs_diff(expected.0) <= 12
        && actual.1.abs_diff(expected.1) <= 12
        && actual.2.abs_diff(expected.2) <= 12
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

    let size = 220;
    let (x, y) = primary_work_center_origin(size);
    let center = POINT {
        x: x + size / 2,
        y: y + size / 2,
    };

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
    }

    // 泵送消息循环 160ms，等待 DWM 完成合成与重绘
    pump_messages_for(Duration::from_millis(160));

    let captured_rgb = capture_screen_pixel(center.x, center.y)?;
    let hit_hwnd = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::WindowFromPoint(center) };
    let fg_hwnd = unsafe { GetForegroundWindow() };

    unsafe {
        let _ = DestroyWindow(overlay_hwnd);
        let _ = DestroyWindow(target_hwnd);
    }
    pump_messages_for(Duration::from_millis(20));

    let capture_sees_underlying = color_close(captured_rgb, TARGET_RGB);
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
        expected_rgb: TARGET_RGB,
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
        paint_solid_window(hwnd, rgb(TARGET_RGB.0, TARGET_RGB.1, TARGET_RGB.2));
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

fn primary_work_center_origin(size: i32) -> (i32, i32) {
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
            let cx = (info.rcWork.left + info.rcWork.right) / 2;
            let cy = (info.rcWork.top + info.rcWork.bottom) / 2;
            return (cx - size / 2, cy - size / 2);
        }
    }
    (140, 140)
}

fn paint_solid_window(hwnd: HWND, color: COLORREF) {
    unsafe {
        let mut ps: windows_sys::Win32::Graphics::Gdi::PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        if !hdc.is_null() {
            let brush = CreateSolidBrush(color);
            let rect = RECT {
                left: 0,
                top: 0,
                right: 400,
                bottom: 400,
            };
            FillRect(hdc, &rect, brush);
            DeleteObject(brush);
            EndPaint(hwnd, &ps);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
