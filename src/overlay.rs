//! 多屏隐私防窥遮罩窗口（待机时钟 · 极简息屏 + 5 套可选原生背景）：
//! - 支持用户在主界面自由选择 5 套背景主题：深海极光幕、静谧星野、暮色山峦、暗影等高线、午夜散景；
//! - 主副屏独立窗口与 DPI 感知，全部启用 WDA_EXCLUDEFROMCAPTURE + 点击穿透 + 不抢焦点；
//! - 150ms 定时通过 GW_HWNDPREV 守护全屏置顶并触发系统弹层检查，背景静态位图按屏缓存，时钟/输入区双缓冲局部刷新。

use std::collections::HashMap;
use std::f32::consts::PI;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};

use std::time::Instant;
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_EXCLUDED_FROM_PEEK, DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    Arc, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CALCRECT,
    DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint,
    EnumDisplayMonitors, FW_BOLD, FW_LIGHT, FW_NORMAL, FW_SEMIBOLD, GetMonitorInfoW, HALFTONE,
    HBITMAP, HDC, HFONT, HMONITOR, InvalidateRect, LineTo, MONITORINFOEXW, MoveToEx,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, RoundRect, SRCCOPY, SelectObject, SetBkMode,
    SetBrushOrgEx, SetStretchBltMode, SetTextColor, StretchBlt, TRANSPARENT, UpdateWindow,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyWindow, GW_HWNDPREV, GetClientRect, GetSystemMetrics, GetWindow,
    GetWindowRect, GetWindowThreadProcessId, HTTRANSPARENT, HWND_TOPMOST, IsWindowVisible,
    KillTimer, LWA_ALPHA, MA_NOACTIVATE, MONITORINFOF_PRIMARY, PostMessageW, RegisterClassExW,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowPos, ShowWindow,
    WDA_EXCLUDEFROMCAPTURE, WINDOWPOS, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ERASEBKGND,
    WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WM_TIMER, WM_WINDOWPOSCHANGED, WM_WINDOWPOSCHANGING,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::aa_draw::AaSurface;
use crate::config::LockBackground;
use crate::messages::{WM_APP_DISPLAY_CHANGE, WM_APP_LOCK_TICK};
use crate::shell_flyout::request_flyout_check;
use crate::uiaccess::{ZBID_UIACCESS, create_window_in_uiaccess_band};
use crate::unlock_state::OverlayViewModel;
use crate::win_util::{local_clock_strings, to_wide};

const OVERLAY_CLASS_NAME: &str = "VeilLock_OverlayWindowClass";
const LOCK_TICK_TIMER_ID: usize = 101;
const LOCK_TICK_INTERVAL_MS: u32 = 500;
const TOPMOST_GUARD_TIMER_ID: usize = 102;
const TOPMOST_GUARD_INTERVAL_MS: u32 = 150;

const MAX_BACKDROP_CACHE_ENTRIES: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BackdropCacheKey {
    width: i32,
    height: i32,
    dpi_bucket: u32,
    is_primary: bool,
    background: LockBackground,
}

static OVERLAY_VIEW: OnceLock<Mutex<OverlayViewModel>> = OnceLock::new();
static OVERLAY_WINDOWS: OnceLock<Mutex<HashMap<isize, WindowRenderState>>> = OnceLock::new();
static BACKDROP_CACHE: OnceLock<Mutex<Vec<(BackdropCacheKey, isize)>>> = OnceLock::new();
static OVERLAY_OWNER_HWND: AtomicIsize = AtomicIsize::new(0);
static FLYOUT_CHECK_ENABLED: AtomicBool = AtomicBool::new(true);
static OVERLAY_CLASS_REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();

/// 控制遮罩定时器是否向宿主投递 `WM_APP_SHELL_FLYOUT_CHECK`（虚拟屏扩展模式下关闭以消除无效唤醒）。
pub fn set_flyout_check_enabled(enabled: bool) {
    FLYOUT_CHECK_ENABLED.store(enabled, Ordering::Release);
}

fn backdrop_cache() -> &'static Mutex<Vec<(BackdropCacheKey, isize)>> {
    BACKDROP_CACHE.get_or_init(|| Mutex::new(Vec::with_capacity(MAX_BACKDROP_CACHE_ENTRIES)))
}

/// 释放跨锁屏复用的背景静态位图缓存（在程序退出且所有遮罩窗口已销毁后调用）。
pub fn clear_backdrop_cache() {
    if let Ok(mut cache) = backdrop_cache().lock() {
        for (_, raw) in cache.drain(..) {
            if raw != 0 {
                unsafe {
                    let _ = DeleteObject(raw as HBITMAP);
                }
            }
        }
    }
}

#[inline]
pub fn normalize_dpi_bucket(dpi: u32) -> u32 {
    if dpi >= 96 { dpi } else { 96 }
}

/// 拦截外部（如虚拟屏切主屏瞬间的跨屏 DPI 广播）对遮罩窗口发起的非预期 `cx`/`cy` 缩放。
pub fn clamp_external_overlay_resize(
    flags: u32,
    req_cx: i32,
    req_cy: i32,
    expected_w: i32,
    expected_h: i32,
    internal_pos_updating: bool,
) -> Option<(i32, i32)> {
    if internal_pos_updating || (flags & SWP_NOSIZE) != 0 || expected_w <= 0 || expected_h <= 0 {
        return None;
    }
    if req_cx != expected_w || req_cy != expected_h {
        Some((expected_w, expected_h))
    } else {
        None
    }
}

/// 在后台线程按当前显示器真实物理尺寸与有效 DPI 预热静态背景缓存（消除首次锁屏像素生成耗时与高分屏缓存未命中，跳过停靠态虚拟屏）。
pub fn prewarm_backdrops_for_current_monitors(background: LockBackground) {
    let excluded_vdd = crate::display_session::active_mtt_vdd_device_names();
    let monitors = enumerate_monitors();
    for mon in monitors {
        if excluded_vdd
            .iter()
            .any(|vdd| vdd.eq_ignore_ascii_case(&mon.device_name))
        {
            continue;
        }
        let width = mon.width.max(320);
        let height = mon.height.max(240);
        let dpi_bucket = normalize_dpi_bucket(mon.dpi);
        let dpi_scale = (dpi_bucket as f32 / 96.0).clamp(1.0, 3.0);
        let cache_key = BackdropCacheKey {
            width,
            height,
            dpi_bucket,
            is_primary: mon.is_primary,
            background,
        };
        let exists = backdrop_cache()
            .lock()
            .map(|cache| cache.iter().any(|(k, _)| *k == cache_key))
            .unwrap_or(false);
        if exists {
            continue;
        }
        let layout = compute_standby_layout(width, height, dpi_scale, mon.is_primary);
        let built = unsafe {
            build_static_backdrop_bitmap(
                null_mut(),
                width,
                height,
                mon.is_primary,
                background,
                &layout,
            )
        };
        if built.is_null() {
            continue;
        }
        let evicted = backdrop_cache()
            .lock()
            .ok()
            .and_then(|mut cache| {
                insert_bounded_cache(
                    &mut cache,
                    cache_key,
                    built as isize,
                    MAX_BACKDROP_CACHE_ENTRIES,
                )
            })
            .unwrap_or(0);
        if evicted != 0 {
            unsafe {
                let _ = DeleteObject(evicted as HBITMAP);
            }
        }
    }
}

/// 判断已有遮罩窗口能否直接通过 `SetWindowPos` 原地平移复用（避免显示拓扑变更时销毁重建引发 DWM 阻塞与闪黑）。
pub fn can_reuse_overlay_window(existing: &MonitorDesc, target: &MonitorDesc) -> bool {
    !existing.device_name.is_empty()
        && existing
            .device_name
            .eq_ignore_ascii_case(&target.device_name)
        && existing.width == target.width
        && existing.height == target.height
        && normalize_dpi_bucket(existing.dpi) == normalize_dpi_bucket(target.dpi)
        && existing.is_primary == target.is_primary
}

fn insert_bounded_cache<K: PartialEq, V>(
    entries: &mut Vec<(K, V)>,
    key: K,
    value: V,
    max_entries: usize,
) -> Option<V> {
    if let Some(pos) = entries.iter().position(|(k, _)| *k == key) {
        let (_, old) = entries.remove(pos);
        entries.push((key, value));
        return Some(old);
    }
    let evicted = if entries.len() >= max_entries {
        Some(entries.remove(0).1)
    } else {
        None
    };
    entries.push((key, value));
    evicted
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorDesc {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub dpi: u32,
    pub is_primary: bool,
    pub device_name: String,
}

struct WindowRenderState {
    is_primary: bool,
    device_name: String,
    expected_w: i32,
    expected_h: i32,
    dpi_bucket: u32,
    internal_pos_updating: bool,
    logged_backdrop_hit: bool,
    input_zone_rect: Option<RECT>,
    clock_zone_rect: Option<RECT>,
}

fn default_view_model() -> OverlayViewModel {
    let (clock_time, clock_date) = local_clock_strings();
    OverlayViewModel {
        entered_len: 0,
        caps_lock: false,
        status_text: String::new(),
        is_error_status: false,
        is_verifying: false,
        cursor_visible: true,
        elevated_warning: false,
        clock_time,
        clock_date,
        background: LockBackground::Aurora,
    }
}

fn overlay_view() -> &'static Mutex<OverlayViewModel> {
    OVERLAY_VIEW.get_or_init(|| Mutex::new(default_view_model()))
}

fn overlay_windows() -> &'static Mutex<HashMap<isize, WindowRenderState>> {
    OVERLAY_WINDOWS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

#[inline]
fn pack_bgra(r: f32, g: f32, b: f32) -> u32 {
    let ur = (r.clamp(0.0, 255.0) as u32) & 0xFF;
    let ug = (g.clamp(0.0, 255.0) as u32) & 0xFF;
    let ub = (b.clamp(0.0, 255.0) as u32) & 0xFF;
    (ur << 16) | (ug << 8) | ub
}

/// 枚举当前所有物理显示器矩形及主屏标记；异常时回退为虚拟桌面单屏。
pub fn enumerate_monitors() -> Vec<MonitorDesc> {
    let mut monitors: Vec<MonitorDesc> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(monitor_enum_proc),
            (&mut monitors as *mut Vec<MonitorDesc>) as LPARAM,
        );
    }
    if monitors.is_empty() {
        let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(1);
        let height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(1);
        monitors.push(MonitorDesc {
            x,
            y,
            width,
            height,
            dpi: 96,
            is_primary: true,
            device_name: String::new(),
        });
    } else if !monitors.iter().any(|m| m.is_primary) {
        monitors[0].is_primary = true;
    }
    monitors.sort_by_key(|m| !m.is_primary);
    monitors
}

unsafe extern "system" fn monitor_enum_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _lprc: *mut RECT,
    dw_data: LPARAM,
) -> i32 {
    let list = unsafe { &mut *(dw_data as *mut Vec<MonitorDesc>) };
    let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(hmonitor, (&mut info as *mut MONITORINFOEXW).cast()) } != 0 {
        let rc = info.monitorInfo.rcMonitor;
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let dpi = if unsafe {
            GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)
        } == 0
        {
            normalize_dpi_bucket(dpi_x)
        } else {
            96
        };
        let len = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let device_name = String::from_utf16_lossy(&info.szDevice[..len]);
        list.push(MonitorDesc {
            x: rc.left,
            y: rc.top,
            width: w,
            height: h,
            dpi,
            is_primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
            device_name,
        });
    }
    1
}

fn ensure_overlay_class_registered() -> Result<(), String> {
    OVERLAY_CLASS_REGISTERED
        .get_or_init(|| {
            let class_name = to_wide(OVERLAY_CLASS_NAME);
            let hinstance = unsafe { GetModuleHandleW(null()) };
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(overlay_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: null_mut(),
            };
            let atom = unsafe { RegisterClassExW(&wc) };
            if atom == 0 {
                return Err("注册隐私遮罩窗口类失败".to_string());
            }
            Ok(())
        })
        .clone()
}

struct MonitorOverlayWindow {
    hwnd: HWND,
    is_primary: bool,
    band: u32,
    desc: MonitorDesc,
}

impl MonitorOverlayWindow {
    fn create(mon: MonitorDesc) -> Result<Self, String> {
        let class_name = to_wide(OVERLAY_CLASS_NAME);
        let title = if mon.is_primary {
            to_wide("VeilLock Overlay (Primary)")
        } else {
            to_wide("VeilLock Overlay (Secondary)")
        };
        let hinstance = unsafe { GetModuleHandleW(null()) };

        let ex_style =
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE;

        let (hwnd, band) = create_window_in_uiaccess_band(
            ex_style,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            mon.x,
            mon.y,
            mon.width,
            mon.height,
            hinstance,
        );
        if hwnd.is_null() {
            return Err("创建显示器隐私遮罩窗口失败".to_string());
        }

        if unsafe { SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA) } == 0 {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return Err("设置遮罩分层属性（SetLayeredWindowAttributes）失败".to_string());
        }

        if unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) } == 0 {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return Err(
                "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) 失败：需要 Windows 10 2004 及以上版本，已中止锁定以免遮挡 AI 截屏"
                    .to_string(),
            );
        }

        // 禁用 DWM 窗口过渡动画并启用 DWMWA_EXCLUDED_FROM_PEEK（防止 Aero Peek / 显示桌面悬停透视底层画面）
        let flag_on: i32 = 1;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TRANSITIONS_FORCEDISABLED as u32,
                (&flag_on as *const i32).cast(),
                size_of::<i32>() as u32,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_EXCLUDED_FROM_PEEK as u32,
                (&flag_on as *const i32).cast(),
                size_of::<i32>() as u32,
            );
        }

        let pinned_dpi = normalize_dpi_bucket(mon.dpi);
        if let Ok(mut map) = overlay_windows().lock() {
            map.insert(
                hwnd as isize,
                WindowRenderState {
                    is_primary: mon.is_primary,
                    device_name: mon.device_name.clone(),
                    expected_w: mon.width,
                    expected_h: mon.height,
                    dpi_bucket: pinned_dpi,
                    internal_pos_updating: false,
                    logged_backdrop_hit: false,
                    input_zone_rect: None,
                    clock_zone_rect: None,
                },
            );
        }

        crate::diag::log(&format!(
            "overlay create hwnd=0x{:X} band={band} dev={} primary={} rect=({},{},{}x{}) dpi={}",
            hwnd as usize,
            mon.device_name,
            mon.is_primary,
            mon.x,
            mon.y,
            mon.width,
            mon.height,
            pinned_dpi
        ));

        unsafe {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        set_overlay_window_pos_internal(
            hwnd,
            mon.x,
            mon.y,
            mon.width,
            mon.height,
            pinned_dpi,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        unsafe {
            let _ = InvalidateRect(hwnd, null(), 1);
            let _ = UpdateWindow(hwnd);
            if mon.is_primary {
                let _ = SetTimer(hwnd, LOCK_TICK_TIMER_ID, LOCK_TICK_INTERVAL_MS, None);
                let _ = SetTimer(
                    hwnd,
                    TOPMOST_GUARD_TIMER_ID,
                    TOPMOST_GUARD_INTERVAL_MS,
                    None,
                );
            }
        }

        let is_primary = mon.is_primary;
        Ok(Self {
            hwnd,
            is_primary,
            band,
            desc: mon,
        })
    }

    fn ensure_topmost(&self) {
        if !self.hwnd.is_null() {
            ensure_single_overlay_topmost(self.hwnd);
        }
    }

    fn invalidate_all(&self) {
        if !self.hwnd.is_null() {
            unsafe {
                let _ = InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }

    fn invalidate_input_zone(&self) {
        if self.hwnd.is_null() {
            return;
        }
        let rect = overlay_windows().lock().ok().and_then(|map| {
            map.get(&(self.hwnd as isize))
                .and_then(|s| s.input_zone_rect)
        });
        unsafe {
            if let Some(rc) = rect {
                let _ = InvalidateRect(self.hwnd, &rc, 0);
            } else {
                let _ = InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }

    fn invalidate_clock_zone(&self) {
        if self.hwnd.is_null() {
            return;
        }
        let rect = overlay_windows().lock().ok().and_then(|map| {
            map.get(&(self.hwnd as isize))
                .and_then(|s| s.clock_zone_rect)
        });
        unsafe {
            if let Some(rc) = rect {
                let _ = InvalidateRect(self.hwnd, &rc, 0);
            } else {
                let _ = InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }
}

impl Drop for MonitorOverlayWindow {
    fn drop(&mut self) {
        if !self.hwnd.is_null() {
            let key = self.hwnd as isize;
            unsafe {
                if self.is_primary {
                    let _ = KillTimer(self.hwnd, LOCK_TICK_TIMER_ID);
                    let _ = KillTimer(self.hwnd, TOPMOST_GUARD_TIMER_ID);
                }
                ShowWindow(self.hwnd, SW_HIDE);
                let _ = DestroyWindow(self.hwnd);
            }
            if let Ok(mut map) = overlay_windows().lock() {
                map.remove(&key);
            }
            self.hwnd = null_mut();
        }
    }
}

pub fn filter_overlay_monitors(
    monitors: Vec<MonitorDesc>,
    excluded_devices: &[String],
    preferred_primary_device: Option<&str>,
) -> Vec<MonitorDesc> {
    let mut filtered: Vec<MonitorDesc> = monitors
        .into_iter()
        .filter(|m| {
            !excluded_devices
                .iter()
                .any(|ex| !ex.is_empty() && ex.eq_ignore_ascii_case(&m.device_name))
        })
        .collect();
    if filtered.is_empty() {
        return filtered;
    }
    if let Some(pref) = preferred_primary_device
        && let Some(pos) = filtered
            .iter()
            .position(|m| m.device_name.eq_ignore_ascii_case(pref))
    {
        for m in &mut filtered {
            m.is_primary = false;
        }
        filtered[pos].is_primary = true;
    } else if !filtered.iter().any(|m| m.is_primary) {
        filtered[0].is_primary = true;
    }
    filtered.sort_by_key(|m| !m.is_primary);
    filtered
}

pub struct PrivacyOverlay {
    windows: Vec<MonitorOverlayWindow>,
    excluded_devices: Vec<String>,
    preferred_primary_device: Option<String>,
}

impl PrivacyOverlay {
    #[allow(dead_code)]
    pub fn show(owner_hwnd: HWND, initial_view: OverlayViewModel) -> Result<Self, String> {
        Self::show_for_device_filter(owner_hwnd, initial_view, &[], None)
    }

    pub fn show_for_device_filter(
        owner_hwnd: HWND,
        initial_view: OverlayViewModel,
        excluded_devices: &[String],
        preferred_primary_device: Option<&str>,
    ) -> Result<Self, String> {
        ensure_overlay_class_registered()?;
        OVERLAY_OWNER_HWND.store(owner_hwnd as isize, Ordering::Release);
        if let Ok(mut guard) = overlay_view().lock() {
            *guard = initial_view;
        }

        let monitors = filter_overlay_monitors(
            enumerate_monitors(),
            excluded_devices,
            preferred_primary_device,
        );
        if monitors.is_empty() {
            OVERLAY_OWNER_HWND.store(0, Ordering::Release);
            return Err("未找到可覆盖的物理显示器".to_string());
        }
        let mut windows = Vec::with_capacity(monitors.len());
        for mon in monitors {
            match MonitorOverlayWindow::create(mon) {
                Ok(w) => windows.push(w),
                Err(err) => {
                    drop(windows);
                    OVERLAY_OWNER_HWND.store(0, Ordering::Release);
                    return Err(err);
                }
            }
        }

        Ok(Self {
            windows,
            excluded_devices: excluded_devices.to_vec(),
            preferred_primary_device: preferred_primary_device.map(ToOwned::to_owned),
        })
    }

    pub fn update_view(&self, view: OverlayViewModel) {
        let (bg_changed, input_changed, clock_changed) =
            if let Ok(mut guard) = overlay_view().lock() {
                if *guard == view {
                    (false, false, false)
                } else {
                    let bg = guard.background != view.background;
                    let clk =
                        guard.clock_time != view.clock_time || guard.clock_date != view.clock_date;
                    let inp = guard.entered_len != view.entered_len
                        || guard.caps_lock != view.caps_lock
                        || guard.status_text != view.status_text
                        || guard.is_error_status != view.is_error_status
                        || guard.is_verifying != view.is_verifying
                        || guard.cursor_visible != view.cursor_visible
                        || guard.elevated_warning != view.elevated_warning;
                    *guard = view;
                    (bg, inp, clk)
                }
            } else {
                (true, true, true)
            };

        if bg_changed {
            for w in &self.windows {
                w.invalidate_all();
            }
            return;
        }
        if clock_changed {
            for w in &self.windows {
                w.invalidate_clock_zone();
            }
        }
        if input_changed {
            for w in &self.windows {
                if w.is_primary {
                    w.invalidate_input_zone();
                }
            }
        }
    }

    pub fn all_in_uiaccess_band(&self) -> bool {
        !self.windows.is_empty() && self.windows.iter().all(|w| w.band == ZBID_UIACCESS)
    }

    pub fn ensure_topmost(&self) {
        for w in &self.windows {
            w.ensure_topmost();
        }
    }

    pub fn update_excluded_devices(&mut self, excluded_devices: &[String]) {
        self.excluded_devices = excluded_devices.to_vec();
    }

    pub fn update_preferred_primary_device(&mut self, preferred_primary_device: Option<&str>) {
        self.preferred_primary_device = preferred_primary_device.map(ToOwned::to_owned);
    }

    pub fn sync_monitors_and_topmost(&mut self, view: OverlayViewModel) {
        if let Ok(mut guard) = overlay_view().lock() {
            *guard = view;
        }
        let monitors = filter_overlay_monitors(
            enumerate_monitors(),
            &self.excluded_devices,
            self.preferred_primary_device.as_deref(),
        );
        if monitors.is_empty() {
            return;
        }
        if self.windows.len() == monitors.len()
            && self
                .windows
                .iter()
                .zip(monitors.iter())
                .all(|(w, m)| w.desc == *m)
        {
            self.ensure_topmost();
            return;
        }
        // 当各显示器仅坐标发生平移（尺寸/主副角色/设备名不变）时，直接 SetWindowPos 复用现有 HWND，避免重建造成数百毫秒 DWM 卡顿
        if self.windows.len() == monitors.len()
            && monitors.iter().all(|m| {
                self.windows
                    .iter()
                    .any(|w| can_reuse_overlay_window(&w.desc, m))
            })
        {
            for m in monitors {
                if let Some(win) = self
                    .windows
                    .iter_mut()
                    .find(|w| can_reuse_overlay_window(&w.desc, &m))
                {
                    let mut cur = RECT {
                        left: 0,
                        top: 0,
                        right: 0,
                        bottom: 0,
                    };
                    let got_rect = unsafe { GetWindowRect(win.hwnd, &mut cur) } != 0;
                    let same_pos = got_rect && cur.left == m.x && cur.top == m.y;
                    let same_size = got_rect
                        && (cur.right - cur.left) == m.width
                        && (cur.bottom - cur.top) == m.height;
                    if same_pos && same_size {
                        win.ensure_topmost();
                    } else {
                        let mut flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
                        if same_size {
                            flags |= SWP_NOSIZE;
                        }
                        if same_pos {
                            flags |= SWP_NOMOVE;
                        }
                        crate::diag::log(&format!(
                            "overlay reuse-move hwnd=0x{:X} dev={} ({},{},{}x{}) -> ({},{},{}x{}) dpi={}",
                            win.hwnd as usize,
                            m.device_name,
                            cur.left,
                            cur.top,
                            cur.right - cur.left,
                            cur.bottom - cur.top,
                            m.x,
                            m.y,
                            m.width,
                            m.height,
                            normalize_dpi_bucket(m.dpi)
                        ));
                        set_overlay_window_pos_internal(
                            win.hwnd,
                            m.x,
                            m.y,
                            m.width,
                            m.height,
                            normalize_dpi_bucket(m.dpi),
                            flags,
                        );
                        unsafe {
                            let _ = InvalidateRect(win.hwnd, null(), 0);
                            let _ = UpdateWindow(win.hwnd);
                        }
                    }
                    win.desc = m;
                }
            }
            return;
        }
        crate::diag::log(&format!(
            "overlay sync rebuild old_count={} new_count={}",
            self.windows.len(),
            monitors.len()
        ));
        let mut rebuilt = Vec::with_capacity(monitors.len());
        for mon in monitors {
            match MonitorOverlayWindow::create(mon) {
                Ok(w) => rebuilt.push(w),
                Err(_) => {
                    drop(rebuilt);
                    self.ensure_topmost();
                    return;
                }
            }
        }
        self.windows = rebuilt;
    }
}

impl Drop for PrivacyOverlay {
    fn drop(&mut self) {
        OVERLAY_OWNER_HWND.store(0, Ordering::Release);
        self.windows.clear();
    }
}

fn has_external_window_above(hwnd: HWND) -> bool {
    let self_pid = std::process::id();
    let mut cur = unsafe { GetWindow(hwnd, GW_HWNDPREV) };
    let mut steps = 0u32;
    while !cur.is_null() && steps < 64 {
        if unsafe { IsWindowVisible(cur) } != 0 {
            let mut pid = 0u32;
            unsafe {
                let _ = GetWindowThreadProcessId(cur, &mut pid);
            }
            if pid != 0 && pid != self_pid {
                return true;
            }
        }
        cur = unsafe { GetWindow(cur, GW_HWNDPREV) };
        steps += 1;
    }
    false
}

fn set_overlay_window_pos_internal(
    hwnd: HWND,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    dpi_bucket: u32,
    flags: u32,
) {
    if let Ok(mut map) = overlay_windows().lock()
        && let Some(st) = map.get_mut(&(hwnd as isize))
    {
        st.expected_w = width;
        st.expected_h = height;
        st.dpi_bucket = normalize_dpi_bucket(dpi_bucket);
        st.internal_pos_updating = true;
    }
    unsafe {
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, width, height, flags);
    }
    if let Ok(mut map) = overlay_windows().lock()
        && let Some(st) = map.get_mut(&(hwnd as isize))
    {
        st.internal_pos_updating = false;
    }
}

fn ensure_single_overlay_topmost(hwnd: HWND) {
    if hwnd.is_null() {
        return;
    }
    if has_external_window_above(hwnd) {
        unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
        }
    }
}

fn ensure_all_overlays_topmost() {
    let hwnds: Vec<HWND> = overlay_windows()
        .lock()
        .map(|map| map.keys().map(|&k| k as HWND).collect())
        .unwrap_or_default();
    for hwnd in hwnds {
        ensure_single_overlay_topmost(hwnd);
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_ERASEBKGND => 1,
        WM_DPICHANGED => {
            // 遮罩窗口严格绑定物理显示器原始像素与固定 DPI，拒绝虚拟屏切换瞬间的跨屏 WM_DPICHANGED 缩放
            let req_dpi_x = (w_param & 0xFFFF) as u32;
            let req_dpi_y = ((w_param >> 16) & 0xFFFF) as u32;
            let pinned = overlay_windows().lock().ok().and_then(|map| {
                map.get(&(hwnd as isize))
                    .map(|st| (st.device_name.clone(), st.dpi_bucket))
            });
            crate::diag::log(&format!(
                "overlay WM_DPICHANGED suppressed hwnd=0x{:X} req={}x{} pinned={pinned:?}",
                hwnd as usize, req_dpi_x, req_dpi_y
            ));
            0
        }
        WM_WINDOWPOSCHANGING => {
            if l_param != 0 {
                let wp = unsafe { &mut *(l_param as *mut WINDOWPOS) };
                let clamped = overlay_windows().lock().ok().and_then(|map| {
                    let st = map.get(&(hwnd as isize))?;
                    let (ew, eh) = clamp_external_overlay_resize(
                        wp.flags,
                        wp.cx,
                        wp.cy,
                        st.expected_w,
                        st.expected_h,
                        st.internal_pos_updating,
                    )?;
                    Some((ew, eh, st.device_name.clone()))
                });
                if let Some((ew, eh, dev)) = clamped {
                    let old_cx = wp.cx;
                    let old_cy = wp.cy;
                    wp.cx = ew;
                    wp.cy = eh;
                    crate::diag::log(&format!(
                        "overlay WM_WINDOWPOSCHANGING clamped resize hwnd=0x{:X} dev={dev} req={old_cx}x{old_cy} -> {ew}x{eh} flags=0x{:X}",
                        hwnd as usize, wp.flags
                    ));
                }
            }
            0
        }
        WM_WINDOWPOSCHANGED => {
            if l_param != 0 {
                let wp = unsafe { &*(l_param as *const WINDOWPOS) };
                if (wp.flags & (SWP_NOMOVE | SWP_NOSIZE)) != (SWP_NOMOVE | SWP_NOSIZE) {
                    crate::diag::log(&format!(
                        "overlay WM_WINDOWPOSCHANGED hwnd=0x{:X} rect=({},{},{}x{}) flags=0x{:X}",
                        hwnd as usize, wp.x, wp.y, wp.cx, wp.cy, wp.flags
                    ));
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
        }
        WM_DISPLAYCHANGE => {
            let owner = OVERLAY_OWNER_HWND.load(Ordering::Acquire) as HWND;
            if !owner.is_null() {
                unsafe {
                    let _ = PostMessageW(owner, WM_APP_DISPLAY_CHANGE, 0, 0);
                }
            }
            0
        }
        WM_TIMER => {
            if w_param == TOPMOST_GUARD_TIMER_ID {
                ensure_all_overlays_topmost();
                if FLYOUT_CHECK_ENABLED.load(Ordering::Acquire) {
                    let owner = OVERLAY_OWNER_HWND.load(Ordering::Acquire) as HWND;
                    if !owner.is_null() {
                        request_flyout_check(owner);
                    }
                }
            } else if w_param == LOCK_TICK_TIMER_ID {
                ensure_all_overlays_topmost();
                let owner = OVERLAY_OWNER_HWND.load(Ordering::Acquire) as HWND;
                if !owner.is_null() {
                    if FLYOUT_CHECK_ENABLED.load(Ordering::Acquire) {
                        request_flyout_check(owner);
                    }
                    unsafe {
                        let _ = PostMessageW(owner, WM_APP_LOCK_TICK, 0, 0);
                    }
                }
            }
            0
        }
        WM_PAINT => {
            paint_overlay_window(hwnd);
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) },
    }
}

#[derive(Clone, Copy)]
struct StandbyLayout {
    scale: f32,
    center_x: i32,
    lock_size: i32,
    lock_top: i32,
    clock_zone: RECT,
    input_zone: RECT,
}

fn compute_standby_layout(
    width: i32,
    height: i32,
    dpi_scale: f32,
    is_primary: bool,
) -> StandbyLayout {
    let short_side = width.min(height) as f32;
    let max_fit = if is_primary {
        (width as f32 / 560.0).min(height as f32 / 460.0)
    } else {
        (width as f32 / 520.0).min(height as f32 / 420.0)
    };
    let scale = dpi_scale
        .min((short_side / 900.0).max(0.75))
        .min(max_fit)
        .clamp(0.65, 2.4);
    let sp = |v: i32| ((v as f32) * scale).round() as i32;
    let center_x = width / 2;

    if is_primary {
        let total_h = sp(384);
        let top = ((height - total_h) / 2).max(sp(40));
        let lock_size = sp(44);
        let lock_top = top;
        let clock_top = lock_top + lock_size + sp(16);
        let clock_w = sp(560).min((width * 9) / 10);
        let clock_h = sp(190);
        let clock_zone = RECT {
            left: center_x - clock_w / 2,
            top: clock_top,
            right: center_x + clock_w / 2,
            bottom: clock_top + clock_h,
        };
        let input_w = sp(440).min((width * 88) / 100);
        let input_h = sp(114);
        let input_top = clock_zone.bottom + sp(36);
        let input_zone = RECT {
            left: center_x - input_w / 2,
            top: input_top,
            right: center_x + input_w / 2,
            bottom: input_top + input_h,
        };
        StandbyLayout {
            scale,
            center_x,
            lock_size,
            lock_top,
            clock_zone,
            input_zone,
        }
    } else {
        let total_h = sp(268);
        let top = ((height - total_h) / 2).max(sp(60));
        let lock_size = sp(50);
        let lock_top = top;
        let clock_top = lock_top + lock_size + sp(22);
        let clock_w = sp(600).min((width * 9) / 10);
        let clock_h = sp(206);
        let clock_zone = RECT {
            left: center_x - clock_w / 2,
            top: clock_top,
            right: center_x + clock_w / 2,
            bottom: clock_top + clock_h,
        };
        StandbyLayout {
            scale,
            center_x,
            lock_size,
            lock_top,
            clock_zone,
            input_zone: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
        }
    }
}

fn rect_intersects(a: RECT, b: RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

fn paint_overlay_window(hwnd: HWND) {
    let view = overlay_view()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| default_view_model());

    let mut client = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        let _ = GetClientRect(hwnd, &mut client);
    }
    let width = (client.right - client.left).max(320);
    let height = (client.bottom - client.top).max(240);

    let (is_primary, pinned_dpi) = overlay_windows()
        .lock()
        .ok()
        .and_then(|map| {
            map.get(&(hwnd as isize))
                .map(|s| (s.is_primary, Some(s.dpi_bucket)))
        })
        .unwrap_or((true, None));
    let dpi_bucket =
        pinned_dpi.unwrap_or_else(|| normalize_dpi_bucket(unsafe { GetDpiForWindow(hwnd) }));
    let dpi_scale = (dpi_bucket as f32 / 96.0).clamp(1.0, 3.0);

    let layout = compute_standby_layout(width, height, dpi_scale, is_primary);

    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        if hdc.is_null() {
            return;
        }

        let cached_bmp = get_or_build_backdrop(
            hwnd,
            hdc,
            width,
            height,
            dpi_bucket,
            is_primary,
            view.background,
            &layout,
        );

        if let Some(bg_bmp) = cached_bmp {
            let bg_dc = CreateCompatibleDC(hdc);
            if !bg_dc.is_null() {
                let old_bg = SelectObject(bg_dc, bg_bmp);
                let dirty = ps.rcPaint;
                let dirty_x = dirty.left.max(0);
                let dirty_y = dirty.top.max(0);
                let dirty_w = (dirty.right - dirty_x).max(0);
                let dirty_h = (dirty.bottom - dirty_y).max(0);

                let only_input = is_primary
                    && dirty.left >= layout.input_zone.left
                    && dirty.top >= layout.input_zone.top
                    && dirty.right <= layout.input_zone.right
                    && dirty.bottom <= layout.input_zone.bottom;
                let only_clock = dirty.left >= layout.clock_zone.left
                    && dirty.top >= layout.clock_zone.top
                    && dirty.right <= layout.clock_zone.right
                    && dirty.bottom <= layout.clock_zone.bottom;

                if !only_input && !only_clock && dirty_w > 0 && dirty_h > 0 {
                    let _ = BitBlt(
                        hdc, dirty_x, dirty_y, dirty_w, dirty_h, bg_dc, dirty_x, dirty_y, SRCCOPY,
                    );
                }

                if rect_intersects(dirty, layout.clock_zone) {
                    blit_zone_with_draw(hdc, bg_dc, layout.clock_zone, |zdc, zw, zh| {
                        draw_clock_zone(zdc, zw, zh, layout.scale, is_primary, &view);
                    });
                }

                if is_primary && rect_intersects(dirty, layout.input_zone) {
                    blit_zone_with_draw(hdc, bg_dc, layout.input_zone, |zdc, zw, zh| {
                        draw_input_zone(zdc, zw, zh, layout.scale, &view);
                    });
                }

                SelectObject(bg_dc, old_bg);
                DeleteDC(bg_dc);
            }
        }

        EndPaint(hwnd, &ps);
    }
}

unsafe fn blit_zone_with_draw<F>(hdc: HDC, bg_dc: HDC, zone: RECT, draw_fn: F)
where
    F: FnOnce(HDC, i32, i32),
{
    let zw = (zone.right - zone.left).max(1);
    let zh = (zone.bottom - zone.top).max(1);
    unsafe {
        let mem_dc = CreateCompatibleDC(hdc);
        let mem_bmp = CreateCompatibleBitmap(hdc, zw, zh);
        if !mem_dc.is_null() && !mem_bmp.is_null() {
            let old = SelectObject(mem_dc, mem_bmp);
            let _ = BitBlt(mem_dc, 0, 0, zw, zh, bg_dc, zone.left, zone.top, SRCCOPY);
            draw_fn(mem_dc, zw, zh);
            let _ = BitBlt(hdc, zone.left, zone.top, zw, zh, mem_dc, 0, 0, SRCCOPY);
            SelectObject(mem_dc, old);
        }
        if !mem_bmp.is_null() {
            DeleteObject(mem_bmp);
        }
        if !mem_dc.is_null() {
            DeleteDC(mem_dc);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn get_or_build_backdrop(
    hwnd: HWND,
    hdc: HDC,
    width: i32,
    height: i32,
    dpi_bucket: u32,
    is_primary: bool,
    background: LockBackground,
    layout: &StandbyLayout,
) -> Option<HBITMAP> {
    let key = hwnd as isize;
    let cache_key = BackdropCacheKey {
        width,
        height,
        dpi_bucket,
        is_primary,
        background,
    };
    let mut cached_bmp = None;
    if let Ok(mut cache) = backdrop_cache().lock()
        && let Some(pos) = cache.iter().position(|(k, _)| *k == cache_key)
    {
        let entry = cache.remove(pos);
        let raw = entry.1;
        cache.push(entry);
        if raw != 0 {
            cached_bmp = Some(raw as HBITMAP);
        }
    }

    let was_cache_hit = cached_bmp.is_some();
    let bmp = if let Some(hit) = cached_bmp {
        hit
    } else {
        let tb = Instant::now();
        let built = unsafe {
            build_static_backdrop_bitmap(hdc, width, height, is_primary, background, layout)
        };
        if built.is_null() {
            return None;
        }
        crate::diag::log(&format!(
            "overlay backdrop BUILD hwnd=0x{:X} size={width}x{height} dpi={dpi_bucket} primary={is_primary} ms={}",
            hwnd as usize,
            tb.elapsed().as_millis()
        ));
        let evicted = backdrop_cache()
            .lock()
            .ok()
            .and_then(|mut cache| {
                insert_bounded_cache(
                    &mut cache,
                    cache_key,
                    built as isize,
                    MAX_BACKDROP_CACHE_ENTRIES,
                )
            })
            .unwrap_or(0);
        if evicted != 0 {
            unsafe {
                let _ = DeleteObject(evicted as HBITMAP);
            }
        }
        built
    };

    let mut log_first_hit = false;
    if let Ok(mut map) = overlay_windows().lock()
        && let Some(st) = map.get_mut(&key)
    {
        st.clock_zone_rect = Some(layout.clock_zone);
        st.input_zone_rect = if is_primary {
            Some(layout.input_zone)
        } else {
            None
        };
        if was_cache_hit && !st.logged_backdrop_hit {
            st.logged_backdrop_hit = true;
            log_first_hit = true;
        }
    }
    if log_first_hit {
        crate::diag::log(&format!(
            "overlay backdrop HIT hwnd=0x{:X} size={width}x{height} dpi={dpi_bucket} primary={is_primary}",
            hwnd as usize
        ));
    }
    Some(bmp)
}

unsafe fn build_static_backdrop_bitmap(
    ref_dc: HDC,
    width: i32,
    height: i32,
    is_primary: bool,
    background: LockBackground,
    layout: &StandbyLayout,
) -> HBITMAP {
    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = width;
    bmi.bmiHeader.biHeight = -height;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;

    let mut bits: *mut std::ffi::c_void = null_mut();
    let dib = unsafe { CreateDIBSection(ref_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
    if dib.is_null() || bits.is_null() {
        return null_mut();
    }

    let pixel_count = (width as usize).saturating_mul(height as usize);
    let pixels = unsafe { std::slice::from_raw_parts_mut(bits as *mut u32, pixel_count) };
    render_background_pixels(pixels, width, height, background, is_primary);

    let mem_dc = unsafe { CreateCompatibleDC(ref_dc) };
    if !mem_dc.is_null() {
        unsafe {
            let old = SelectObject(mem_dc, dib);
            draw_minimal_lock_icon_aa(
                mem_dc,
                layout.center_x - layout.lock_size / 2,
                layout.lock_top,
                layout.lock_size,
            );
            SelectObject(mem_dc, old);
            DeleteDC(mem_dc);
        }
    }

    dib
}

/// 生成任意尺寸的 32-bit DIB 背景预览位图（复用于主控界面的 5 套背景缩略选卡）。
pub fn build_background_thumbnail_bitmap(
    ref_dc: HDC,
    width: i32,
    height: i32,
    background: LockBackground,
) -> HBITMAP {
    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = width;
    bmi.bmiHeader.biHeight = -height;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;

    let mut bits: *mut std::ffi::c_void = null_mut();
    let dib = unsafe { CreateDIBSection(ref_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
    if dib.is_null() || bits.is_null() {
        return null_mut();
    }
    let count = (width as usize).saturating_mul(height as usize);
    let pixels = unsafe { std::slice::from_raw_parts_mut(bits as *mut u32, count) };
    render_background_pixels(pixels, width, height, background, true);
    dib
}

// ============================================================================
// 5 套可选待机时钟背景像素级算法（1:1 移植自 standby-clock-compare.html）
// ============================================================================

struct Mulberry32(u32);

impl Mulberry32 {
    fn next_f32(&mut self) -> f32 {
        self.0 = self.0.wrapping_add(0x6D2B_79F5);
        let mut t = (self.0 ^ (self.0 >> 15)).wrapping_mul(1 | self.0);
        t = t.wrapping_add((t ^ (t >> 7)).wrapping_mul(61 | t)) ^ t;
        ((t ^ (t >> 14)) as f64 / 4_294_967_296.0) as f32
    }
}

pub fn render_background_pixels(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    background: LockBackground,
    is_primary: bool,
) {
    let landscape = width >= height;
    match background {
        LockBackground::Aurora => render_aurora(pixels, width, height),
        LockBackground::Starfield => render_starfield(pixels, width, height, is_primary, landscape),
        LockBackground::Mountains => render_mountains(pixels, width, height),
        LockBackground::Topographic => render_topographic(pixels, width, height, landscape),
        LockBackground::Bokeh => render_bokeh(pixels, width, height, is_primary, landscape),
    }
}

/// B1：深海极光幕（Nordic Aurora）
fn render_aurora(pixels: &mut [u32], width: i32, height: i32) {
    let w = width.max(1) as f32;
    let h = height.max(1) as f32;
    // 预计算与 x 相关的波浪高度与光束条纹，大幅加速全屏渲染
    let mut wave1 = vec![0.0f32; width as usize];
    let mut streak1 = vec![0.0f32; width as usize];
    let mut wave2 = vec![0.0f32; width as usize];
    for x in 0..width as usize {
        let nx = x as f32 / w;
        wave1[x] = 0.34 + 0.09 * (nx * 5.2 + 0.6).sin() + 0.045 * (nx * 9.8 - 1.1).cos();
        streak1[x] = 0.68 + 0.32 * (nx * 26.0 + (nx * 7.0).sin() * 2.0).sin();
        wave2[x] = 0.24 + 0.08 * (nx * 4.4 - 0.8).cos() + 0.04 * (nx * 11.2 + 0.5).sin();
    }

    for y in 0..height as usize {
        let ny = y as f32 / h;
        let base_r = 5.0 + 4.0 * (1.0 - ny);
        let base_g = 10.0 + 7.0 * (1.0 - ny);
        let base_b = 22.0 + 12.0 * (1.0 - ny);
        let bot = ((ny - 0.65) / 0.35).max(0.0);
        let dark = 1.0 - 0.35 * bot;
        let row = y * width as usize;

        for x in 0..width as usize {
            let dy1 = ny - wave1[x];
            let curtain1 = if dy1 < 0.0 {
                (-(dy1 * dy1) / 0.032).exp()
            } else {
                (-(dy1 * dy1) / 0.0045).exp()
            };
            let a1 = curtain1 * streak1[x] * 0.42;

            let dy2 = ny - wave2[x];
            let curtain2 = if dy2 < 0.0 {
                (-(dy2 * dy2) / 0.028).exp()
            } else {
                (-(dy2 * dy2) / 0.008).exp()
            };
            let a2 = curtain2 * 0.32;

            let r = (base_r + 16.0 * a1 + 62.0 * a2) * dark;
            let g = (base_g + 190.0 * a1 + 110.0 * a2) * dark;
            let b = (base_b + 145.0 * a1 + 215.0 * a2) * dark;
            pixels[row + x] = pack_bgra(r, g, b);
        }
    }
}

/// B2：静谧星野 · 银河微尘（Deep Starfield）
fn render_starfield(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    is_primary: bool,
    landscape: bool,
) {
    let w = width.max(1) as f32;
    let h = height.max(1) as f32;
    let slope = if landscape { 0.66 } else { 0.44 };
    let intercept = if landscape { 0.82 } else { 0.72 };

    for y in 0..height as usize {
        let ny = y as f32 / h;
        let base_r = 4.0 + 4.0 * (1.0 - ny);
        let base_g = 7.0 + 6.0 * (1.0 - ny);
        let base_b = 15.0 + 14.0 * (1.0 - ny);
        let row = y * width as usize;

        for x in 0..width as usize {
            let nx = x as f32 / w;
            let diag = ny - (intercept - nx * slope);
            let wave = 0.04 * (nx * 8.0 + ny * 4.0).sin();
            let band = (-((diag + wave) * (diag + wave)) / 0.022).exp();
            let dust = 0.72 + 0.28 * (nx * 21.0 + ny * 17.0).sin() * (nx * 13.0 - ny * 19.0).cos();
            let m = band * dust * 0.26;
            pixels[row + x] = pack_bgra(base_r + 66.0 * m, base_g + 98.0 * m, base_b + 168.0 * m);
        }
    }

    // 确定性伪随机多层星点与亮星微晕
    let mut rng = Mulberry32(if is_primary { 2026_1218 } else { 2026_1219 });
    let scale_factor = (w.min(h) / 360.0).clamp(0.45, 3.2);
    let star_count = if landscape { 220 } else { 195 };

    for _ in 0..star_count {
        let sx = rng.next_f32() * w;
        let sy = rng.next_f32() * h;
        let dcx = sx / w - 0.5;
        let dcy = sy / h - 0.46;
        let center_fade = ((dcx * dcx + dcy * dcy).sqrt() / 0.28).min(1.0);
        let raw_size = if rng.next_f32() < 0.85 {
            0.6 + rng.next_f32() * 0.9
        } else {
            1.5 + rng.next_f32() * 1.1
        };
        let radius = (raw_size * scale_factor * 0.72).max(0.7);
        let alpha = (0.18 + rng.next_f32() * 0.65) * (0.28 + 0.72 * center_fade);
        let tint = rng.next_f32();
        let (sr, sg, sb) = if tint < 0.65 {
            (226.0, 238.0, 255.0)
        } else if tint < 0.85 {
            (186.0, 230.0, 253.0)
        } else {
            (254.0, 243.0, 199.0)
        };

        blend_soft_circle(pixels, width, height, sx, sy, radius, sr, sg, sb, alpha);
        if raw_size > 1.8 && center_fade > 0.75 {
            blend_radial_glow(
                pixels,
                width,
                height,
                sx,
                sy,
                radius * 4.5,
                186.0,
                230.0,
                253.0,
                alpha * 0.35,
            );
        }
    }
}

/// B3：暮色山峦 · 极简剪影（Dusk Mountains）
fn render_mountains(pixels: &mut [u32], width: i32, height: i32) {
    let w = width.max(1) as f32;
    let h = height.max(1) as f32;

    // 预计算 4 层远山脊线高度
    struct LayerSpec {
        base: f32,
        amp: f32,
        freq1: f32,
        freq2: f32,
        ph: f32,
        col: (f32, f32, f32),
        rim: (f32, f32, f32, f32),
    }
    const LAYERS: [LayerSpec; 4] = [
        LayerSpec {
            base: 0.69,
            amp: 0.085,
            freq1: 2.3,
            freq2: 5.7,
            ph: 0.4,
            col: (25.0, 28.0, 48.0),
            rim: (251.0, 191.0, 36.0, 0.22),
        },
        LayerSpec {
            base: 0.76,
            amp: 0.072,
            freq1: 3.1,
            freq2: 7.4,
            ph: 1.9,
            col: (18.0, 21.0, 36.0),
            rim: (148.0, 163.0, 184.0, 0.14),
        },
        LayerSpec {
            base: 0.83,
            amp: 0.058,
            freq1: 2.6,
            freq2: 8.9,
            ph: 3.3,
            col: (11.0, 14.0, 24.0),
            rim: (148.0, 163.0, 184.0, 0.08),
        },
        LayerSpec {
            base: 0.90,
            amp: 0.044,
            freq1: 3.8,
            freq2: 10.5,
            ph: 5.1,
            col: (6.0, 8.0, 14.0),
            rim: (0.0, 0.0, 0.0, 0.0),
        },
    ];

    let mut ridges = vec![[0.0f32; 4]; width as usize];
    for (x, slot) in ridges.iter_mut().enumerate() {
        let nx = x as f32 / w;
        for (li, l) in LAYERS.iter().enumerate() {
            let ridge = (nx * PI * l.freq1 + l.ph).sin() * 0.62
                + (nx * PI * l.freq2 + l.ph * 1.7).sin() * 0.28
                + (nx * PI * (l.freq2 * 1.8) - l.ph).cos() * 0.10;
            slot[li] = h * (l.base - l.amp * (0.5 + 0.5 * ridge));
        }
    }

    let dusk_cx = w * 0.5;
    let dusk_cy = h * 0.76;
    let dusk_r = (w * 0.62).max(200.0);
    let inv_dusk_r2 = 1.0 / (dusk_r * dusk_r);

    for y in 0..height as usize {
        let fy = y as f32;
        let ny = fy / h;
        // 分段天空渐变：#070b16 -> #10182d -> #24223a -> #3a2936 -> #1a1520
        let (sky_r, sky_g, sky_b) = sample_dusk_sky(ny);
        let dy_d = fy - dusk_cy;
        let dy_d2 = dy_d * dy_d;
        let row = y * width as usize;

        for x in 0..width as usize {
            let dx_d = x as f32 - dusk_cx;
            let dist_norm = (dx_d * dx_d + dy_d2) * inv_dusk_r2;
            let mut r = sky_r;
            let mut g = sky_g;
            let mut b = sky_b;

            if dist_norm < 1.2 {
                let d = dist_norm.sqrt();
                let glow = (1.0 - d).max(0.0);
                let g2 = glow * glow;
                r += 245.0 * 0.22 * g2 + 217.0 * 0.07 * glow;
                g += 158.0 * 0.22 * g2 + 119.0 * 0.07 * glow;
                b += 11.0 * 0.22 * g2 + 102.0 * 0.07 * glow;
            }

            // 由远到近叠加 4 层山脊剪影（带 1.5px 抗锯齿边缘与柔和山脊雾光）
            for (li, l) in LAYERS.iter().enumerate() {
                let ry = ridges[x][li];
                let diff = fy - ry;
                if diff > -1.5 {
                    let cov = ((diff + 1.0) / 1.8).clamp(0.0, 1.0);
                    r = r + (l.col.0 - r) * cov;
                    g = g + (l.col.1 - g) * cov;
                    b = b + (l.col.2 - b) * cov;
                    if l.rim.3 > 0.0 && diff.abs() < 2.2 {
                        let rim_a = (1.0 - diff.abs() / 2.2) * l.rim.3;
                        r = r + (l.rim.0 - r) * rim_a;
                        g = g + (l.rim.1 - g) * rim_a;
                        b = b + (l.rim.2 - b) * rim_a;
                    }
                }
            }

            pixels[row + x] = pack_bgra(r, g, b);
        }
    }
}

fn sample_dusk_sky(t: f32) -> (f32, f32, f32) {
    const STOPS: [(f32, f32, f32, f32); 5] = [
        (0.00, 7.0, 11.0, 22.0),
        (0.46, 16.0, 24.0, 45.0),
        (0.76, 36.0, 34.0, 58.0),
        (0.95, 58.0, 41.0, 54.0),
        (1.00, 26.0, 21.0, 32.0),
    ];
    for pair in STOPS.windows(2) {
        let a = pair[0];
        let b = pair[1];
        if t <= b.0 {
            let f = ((t - a.0) / (b.0 - a.0).max(1e-5)).clamp(0.0, 1.0);
            return (
                a.1 + (b.1 - a.1) * f,
                a.2 + (b.2 - a.2) * f,
                a.3 + (b.3 - a.3) * f,
            );
        }
    }
    (26.0, 21.0, 32.0)
}

/// B5：暗影等高线 · 极简地形（Topographic）
fn render_topographic(pixels: &mut [u32], width: i32, height: i32, landscape: bool) {
    let w = width.max(1) as f32;
    let h = height.max(1) as f32;
    let sx = if landscape { 1.0 } else { 0.62 };
    let sy = if landscape { 0.62 } else { 1.0 };

    let mut px_arr = vec![0.0f32; width as usize];
    let mut sin_px09 = vec![0.0f32; width as usize];
    for x in 0..width as usize {
        let px = (x as f32 / w) * 4.6 * sx;
        px_arr[x] = px;
        sin_px09[x] = (px * 0.9).sin();
    }

    for y in 0..height as usize {
        let ny = y as f32 / h;
        let py = ny * 4.6 * sy;
        let cos_py11 = (py * 1.1).cos();
        let py135 = py * 1.35;
        let dcy = ny - 0.48;
        let dcy2 = dcy * dcy;
        let base_r = 9.0 + 3.0 * (1.0 - ny);
        let base_g = 11.0 + 4.0 * (1.0 - ny);
        let base_b = 15.0 + 6.0 * (1.0 - ny);
        let row = y * width as usize;

        for x in 0..width as usize {
            let nx = x as f32 / w;
            let px = px_arr[x];
            let h_val = (px * 1.15 + cos_py11).sin() * 0.48
                + (py135 - sin_px09[x]).cos() * 0.36
                + ((px + py) * 0.85).sin() * 0.24
                + ((px - py) * 1.4).cos() * 0.14;

            let levels = h_val * 7.5;
            let frac = (levels - levels.round()).abs();
            let line = (1.0 - frac / 0.075).max(0.0);

            let dcx = nx - 0.5;
            let dcx2 = dcx * dcx;
            let center_clear = ((dcx2 * 1.3 + dcy2 * 1.6).sqrt() / 0.44).min(1.0);
            let edge_fade = (1.0 - (dcx2 + dcy2).sqrt() * 0.85).max(0.15);
            let la = line * (0.12 + 0.88 * center_clear * center_clear) * edge_fade;

            pixels[row + x] = pack_bgra(base_r + 46.0 * la, base_g + 56.0 * la, base_b + 74.0 * la);
        }
    }
}

/// B6：午夜散景 · 暖雾柔焦（Midnight Bokeh）
fn render_bokeh(pixels: &mut [u32], width: i32, height: i32, is_primary: bool, landscape: bool) {
    let w = width.max(1) as f32;
    let h = height.max(1) as f32;

    for y in 0..height as usize {
        let t = y as f32 / h;
        let (r, g, b) = if t < 0.55 {
            let f = t / 0.55;
            (7.0 + 3.0 * f, 9.0 + 5.0 * f, 17.0 + 7.0 * f)
        } else {
            let f = (t - 0.55) / 0.45;
            (10.0 + 3.0 * f, 14.0 - 2.0 * f, 24.0 - 4.0 * f)
        };
        let packed = pack_bgra(r, g, b);
        let row = y * width as usize;
        pixels[row..row + width as usize].fill(packed);
    }

    const PALETTE: [(f32, f32, f32); 5] = [
        (245.0, 158.0, 11.0),
        (56.0, 189.0, 248.0),
        (251.0, 146.0, 60.0),
        (129.0, 140.0, 248.0),
        (148.0, 163.0, 184.0),
    ];

    let mut rng = Mulberry32(if is_primary { 88421 } else { 88429 });
    let scale_factor = (w.min(h) / 360.0).clamp(0.4, 3.2);
    let count = if landscape { 26 } else { 24 };

    for _ in 0..count {
        let bx = rng.next_f32() * w;
        let by = rng.next_f32() * h;
        let dcx = bx / w - 0.5;
        let dcy = by / h - 0.48;
        let dist = (dcx * dcx + dcy * dcy).sqrt();
        let base_r = if landscape { 24.0 } else { 22.0 }
            + rng.next_f32() * if landscape { 66.0 } else { 58.0 };
        let rad = base_r * scale_factor;
        let col =
            PALETTE[((rng.next_f32() * PALETTE.len() as f32) as usize).min(PALETTE.len() - 1)];
        let base_alpha = (0.045 + rng.next_f32() * 0.085) * if dist < 0.24 { 0.38 } else { 1.0 };

        blend_bokeh_disc(
            pixels, width, height, bx, by, rad, col.0, col.1, col.2, base_alpha,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn blend_soft_circle(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    cx: f32,
    cy: f32,
    radius: f32,
    cr: f32,
    cg: f32,
    cb: f32,
    alpha: f32,
) {
    let x0 = ((cx - radius - 1.0).floor() as i32).max(0);
    let y0 = ((cy - radius - 1.0).floor() as i32).max(0);
    let x1 = ((cx + radius + 1.0).ceil() as i32).min(width - 1);
    let y1 = ((cy + radius + 1.0).ceil() as i32).min(height - 1);
    for y in y0..=y1 {
        let dy = y as f32 - cy;
        let row = (y as usize) * (width as usize);
        for x in x0..=x1 {
            let dx = x as f32 - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist < radius + 0.8 {
                let edge = ((radius + 0.8 - dist) / 1.2).clamp(0.0, 1.0);
                let a = alpha * edge;
                let dst = pixels[row + x as usize];
                let dr = ((dst >> 16) & 0xFF) as f32;
                let dg = ((dst >> 8) & 0xFF) as f32;
                let db = (dst & 0xFF) as f32;
                pixels[row + x as usize] =
                    pack_bgra(dr + (cr - dr) * a, dg + (cg - dg) * a, db + (cb - db) * a);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn blend_radial_glow(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    cx: f32,
    cy: f32,
    radius: f32,
    cr: f32,
    cg: f32,
    cb: f32,
    alpha: f32,
) {
    let x0 = ((cx - radius).floor() as i32).max(0);
    let y0 = ((cy - radius).floor() as i32).max(0);
    let x1 = ((cx + radius).ceil() as i32).min(width - 1);
    let y1 = ((cy + radius).ceil() as i32).min(height - 1);
    let inv_r = 1.0 / radius.max(1.0);
    for y in y0..=y1 {
        let dy = y as f32 - cy;
        let row = (y as usize) * (width as usize);
        for x in x0..=x1 {
            let dx = x as f32 - cx;
            let t = (dx * dx + dy * dy).sqrt() * inv_r;
            if t < 1.0 {
                let a = alpha * (1.0 - t) * (1.0 - t);
                let dst = pixels[row + x as usize];
                let dr = ((dst >> 16) & 0xFF) as f32;
                let dg = ((dst >> 8) & 0xFF) as f32;
                let db = (dst & 0xFF) as f32;
                pixels[row + x as usize] = pack_bgra(dr + cr * a, dg + cg * a, db + cb * a);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn blend_bokeh_disc(
    pixels: &mut [u32],
    width: i32,
    height: i32,
    cx: f32,
    cy: f32,
    radius: f32,
    cr: f32,
    cg: f32,
    cb: f32,
    base_alpha: f32,
) {
    let x0 = ((cx - radius).floor() as i32).max(0);
    let y0 = ((cy - radius).floor() as i32).max(0);
    let x1 = ((cx + radius).ceil() as i32).min(width - 1);
    let y1 = ((cy + radius).ceil() as i32).min(height - 1);
    let inv_r = 1.0 / radius.max(1.0);
    for y in y0..=y1 {
        let dy = y as f32 - cy;
        let row = (y as usize) * (width as usize);
        for x in x0..=x1 {
            let dx = x as f32 - cx;
            let t = (dx * dx + dy * dy).sqrt() * inv_r;
            if t < 1.0 {
                let falloff = if t < 0.72 {
                    0.9 - (t / 0.72) * 0.35
                } else {
                    0.55 * (1.0 - (t - 0.72) / 0.28)
                };
                let a = (base_alpha * falloff).clamp(0.0, 0.9);
                let dst = pixels[row + x as usize];
                let dr = ((dst >> 16) & 0xFF) as f32;
                let dg = ((dst >> 8) & 0xFF) as f32;
                let db = (dst & 0xFF) as f32;
                pixels[row + x as usize] =
                    pack_bgra(dr + (cr - dr) * a, dg + (cg - dg) * a, db + (cb - db) * a);
            }
        }
    }
}

// ============================================================================
// 中间前景：极简锁图标 + 大号实时待机时钟 + 主题色密码条
// ============================================================================

unsafe fn draw_minimal_lock_icon_aa(hdc: HDC, dst_x: i32, dst_y: i32, size: i32) {
    let hi = (size * 2).max(48);
    unsafe {
        let hi_dc = CreateCompatibleDC(hdc);
        let hi_bmp = CreateCompatibleBitmap(hdc, hi, hi);
        if hi_dc.is_null() || hi_bmp.is_null() {
            if !hi_bmp.is_null() {
                DeleteObject(hi_bmp);
            }
            if !hi_dc.is_null() {
                DeleteDC(hi_dc);
            }
            return;
        }
        let old_bmp = SelectObject(hi_dc, hi_bmp);

        SetStretchBltMode(hi_dc, HALFTONE);
        let _ = SetBrushOrgEx(hi_dc, 0, 0, null_mut());
        let _ = StretchBlt(hi_dc, 0, 0, hi, hi, hdc, dst_x, dst_y, size, size, SRCCOPY);

        let p = |norm: f32| (norm * hi as f32).round() as i32;
        let stroke = rgb(203, 213, 225);
        let pen_w = p(0.055).max(3);

        let shackle_pen = CreatePen(PS_SOLID, pen_w, stroke);
        let op = SelectObject(hi_dc, shackle_pen);
        Arc(
            hi_dc,
            p(0.32),
            p(0.16),
            p(0.68),
            p(0.54),
            p(0.68),
            p(0.35),
            p(0.32),
            p(0.35),
        );
        MoveToEx(hi_dc, p(0.32), p(0.35), null_mut());
        LineTo(hi_dc, p(0.32), p(0.46));
        MoveToEx(hi_dc, p(0.68), p(0.35), null_mut());
        LineTo(hi_dc, p(0.68), p(0.46));
        SelectObject(hi_dc, op);
        DeleteObject(shackle_pen);

        let body_brush = CreateSolidBrush(rgb(18, 24, 38));
        let body_pen = CreatePen(PS_SOLID, pen_w, stroke);
        let ob = SelectObject(hi_dc, body_brush);
        let op = SelectObject(hi_dc, body_pen);
        let r = p(0.14).max(4);
        RoundRect(hi_dc, p(0.22), p(0.45), p(0.78), p(0.86), r, r);
        SelectObject(hi_dc, ob);
        SelectObject(hi_dc, op);
        DeleteObject(body_brush);
        DeleteObject(body_pen);

        let dot_brush = CreateSolidBrush(stroke);
        let dot_pen = CreatePen(PS_SOLID, 1, stroke);
        let ob = SelectObject(hi_dc, dot_brush);
        let op = SelectObject(hi_dc, dot_pen);
        Ellipse(hi_dc, p(0.45), p(0.60), p(0.55), p(0.70));
        SelectObject(hi_dc, ob);
        SelectObject(hi_dc, op);
        DeleteObject(dot_brush);
        DeleteObject(dot_pen);

        SetStretchBltMode(hdc, HALFTONE);
        let _ = SetBrushOrgEx(hdc, 0, 0, null_mut());
        let _ = StretchBlt(hdc, dst_x, dst_y, size, size, hi_dc, 0, 0, hi, hi, SRCCOPY);

        SelectObject(hi_dc, old_bmp);
        DeleteObject(hi_bmp);
        DeleteDC(hi_dc);
    }
}

unsafe fn draw_clock_zone(
    hdc: HDC,
    w: i32,
    _h: i32,
    scale: f32,
    is_primary: bool,
    view: &OverlayViewModel,
) {
    let sp = |v: i32| ((v as f32) * scale).round() as i32;
    unsafe {
        SetBkMode(hdc, TRANSPARENT as i32);

        let time_px = sp(if is_primary { 134 } else { 146 }).max(48);
        let time_font = create_clock_font(time_px);
        let old_font = SelectObject(hdc, time_font);
        let time_w = to_wide(&view.clock_time);
        let time_bottom = sp(if is_primary { 144 } else { 156 });

        // 柔和深色投影，确保在极光/星野/暮色等所有背景上时钟读数都极为清晰
        SetTextColor(hdc, rgb(5, 8, 14));
        let mut shadow_rect = RECT {
            left: 0,
            top: sp(3).max(2),
            right: w,
            bottom: time_bottom + sp(3).max(2),
        };
        DrawTextW(
            hdc,
            time_w.as_ptr(),
            -1,
            &mut shadow_rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        SetTextColor(hdc, rgb(248, 250, 252));
        let mut time_rect = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: time_bottom,
        };
        DrawTextW(
            hdc,
            time_w.as_ptr(),
            -1,
            &mut time_rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        let date_font = create_ui_font(
            sp(if is_primary { 24 } else { 26 }).max(14),
            FW_NORMAL as i32,
        );
        SelectObject(hdc, date_font);
        let date_w = to_wide(&view.clock_date);
        SetTextColor(hdc, rgb(8, 12, 20));
        let mut d_shadow = RECT {
            left: 0,
            top: time_bottom + sp(6),
            right: w,
            bottom: time_bottom + sp(44),
        };
        DrawTextW(
            hdc,
            date_w.as_ptr(),
            -1,
            &mut d_shadow,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        SetTextColor(hdc, rgb(203, 213, 225));
        let mut date_rect = RECT {
            left: 0,
            top: time_bottom + sp(4),
            right: w,
            bottom: time_bottom + sp(42),
        };
        DrawTextW(
            hdc,
            date_w.as_ptr(),
            -1,
            &mut date_rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        SelectObject(hdc, old_font);
        DeleteObject(time_font);
        DeleteObject(date_font);
    }
}

/// 将已有 DC 上的指定矩形以 SDF 抗锯齿圆角重绘：先拷贝现有背景像素，再叠加圆角形状，最后写回原 DC。
unsafe fn paint_aa_rounded_slot(
    hdc: HDC,
    rc: RECT,
    radius: f32,
    fill: COLORREF,
    border: COLORREF,
    border_w: f32,
) {
    let pad = 2;
    let x0 = rc.left - pad;
    let y0 = rc.top - pad;
    let sw = (rc.right - rc.left) + pad * 2;
    let sh = (rc.bottom - rc.top) + pad * 2;
    if sw <= 0 || sh <= 0 {
        return;
    }
    let Some(mut surf) = AaSurface::new(hdc, sw, sh) else {
        return;
    };
    surf.copy_from_dc(hdc, x0, y0);
    surf.fill_rounded_rect(
        RECT {
            left: pad,
            top: pad,
            right: pad + (rc.right - rc.left),
            bottom: pad + (rc.bottom - rc.top),
        },
        radius,
        fill,
        border,
        border_w,
    );
    surf.blit_to(hdc, x0, y0);
}

unsafe fn draw_input_zone(hdc: HDC, w: i32, _h: i32, scale: f32, view: &OverlayViewModel) {
    let sp = |v: i32| ((v as f32) * scale).round() as i32;
    let (ar, ag, ab) = view.background.accent_rgb();
    let accent = rgb(ar, ag, ab);
    let accent_border = rgb(
        (ar as f32 * 0.78) as u8,
        (ag as f32 * 0.78) as u8,
        (ab as f32 * 0.78) as u8,
    );

    unsafe {
        SetBkMode(hdc, TRANSPARENT as i32);

        let box_w = sp(384).min(w - sp(8));
        let box_h = sp(56).max(38);
        let left = (w - box_w) / 2;
        let top = sp(4);
        let right = left + box_w;
        let bottom = top + box_h;
        let radius = sp(14).max(8);

        let border_color = if view.is_error_status {
            rgb(248, 113, 113)
        } else if view.is_verifying {
            rgb(56, 189, 248)
        } else {
            accent_border
        };
        paint_aa_rounded_slot(
            hdc,
            RECT {
                left,
                top,
                right,
                bottom,
            },
            radius as f32 * 0.5,
            rgb(13, 17, 26),
            border_color,
            sp(2).max(2) as f32,
        );

        let mid_y = (top + bottom) / 2;
        let caret_color = if view.is_error_status {
            rgb(248, 113, 113)
        } else {
            accent
        };

        if view.entered_len == 0 {
            let ph_font = create_ui_font(sp(17).max(12), FW_NORMAL as i32);
            let old_f = SelectObject(hdc, ph_font);
            SetTextColor(
                hdc,
                if view.is_error_status {
                    rgb(220, 124, 124)
                } else {
                    rgb(122, 138, 162)
                },
            );
            let ph_w = to_wide(if view.is_error_status {
                "请重新输入密码"
            } else {
                "输入密码解锁"
            });
            let mut measure = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            DrawTextW(
                hdc,
                ph_w.as_ptr(),
                -1,
                &mut measure,
                DT_CALCRECT | DT_SINGLELINE,
            );
            let tw = measure.right - measure.left;
            let text_left = (left + right - tw) / 2;

            let mut tr = RECT {
                left: left + sp(12),
                top,
                right: right - sp(12),
                bottom,
            };
            DrawTextW(
                hdc,
                ph_w.as_ptr(),
                -1,
                &mut tr,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );

            if view.cursor_visible {
                let caret_x = (text_left - sp(8)).max(left + sp(16));
                draw_caret(hdc, caret_x, mid_y, sp(22).max(14), caret_color);
            }
            SelectObject(hdc, old_f);
            DeleteObject(ph_font);
        } else {
            let dots_font = create_ui_font(sp(21).max(14), FW_BOLD as i32);
            let old_f = SelectObject(hdc, dots_font);
            SetTextColor(hdc, rgb(248, 250, 252));
            let dots_text = if view.entered_len <= 18 {
                "● ".repeat(view.entered_len).trim_end().to_string()
            } else {
                format!("{} +{}", "●".repeat(16), view.entered_len - 16)
            };
            let dots_w = to_wide(&dots_text);
            let mut measure = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            DrawTextW(
                hdc,
                dots_w.as_ptr(),
                -1,
                &mut measure,
                DT_CALCRECT | DT_SINGLELINE,
            );
            let tw = (measure.right - measure.left).min(right - left - sp(32));

            let mut dr = RECT {
                left: left + sp(14),
                top,
                right: right - sp(14),
                bottom,
            };
            DrawTextW(
                hdc,
                dots_w.as_ptr(),
                -1,
                &mut dr,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );

            if view.cursor_visible {
                let caret_x = ((left + right + tw) / 2 + sp(8)).min(right - sp(14));
                draw_caret(hdc, caret_x, mid_y, sp(24).max(15), caret_color);
            }
            SelectObject(hdc, old_f);
            DeleteObject(dots_font);
        }

        let status_top = bottom + sp(14);
        if !view.status_text.is_empty() {
            let st_font = create_ui_font(sp(15).max(11), FW_NORMAL as i32);
            let old_f = SelectObject(hdc, st_font);
            SetTextColor(
                hdc,
                if view.is_error_status {
                    rgb(248, 113, 113)
                } else if view.is_verifying {
                    rgb(56, 189, 248)
                } else {
                    rgb(186, 198, 218)
                },
            );
            let mut sr = RECT {
                left: 0,
                top: status_top,
                right: w,
                bottom: status_top + sp(28),
            };
            let st_w = to_wide(&view.status_text);
            DrawTextW(
                hdc,
                st_w.as_ptr(),
                -1,
                &mut sr,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            SelectObject(hdc, old_f);
            DeleteObject(st_font);
        } else if view.caps_lock {
            let pill_w = sp(160);
            let pill_h = sp(26);
            let px = (w - pill_w) / 2;
            let py = status_top;
            paint_aa_rounded_slot(
                hdc,
                RECT {
                    left: px,
                    top: py,
                    right: px + pill_w,
                    bottom: py + pill_h,
                },
                pill_h as f32 * 0.5,
                rgb(42, 31, 12),
                rgb(180, 128, 32),
                1.0,
            );

            let c_font = create_ui_font(sp(13).max(10), FW_SEMIBOLD as i32);
            let old_f = SelectObject(hdc, c_font);
            SetTextColor(hdc, rgb(251, 191, 36));
            let mut cr = RECT {
                left: px,
                top: py,
                right: px + pill_w,
                bottom: py + pill_h,
            };
            let cw = to_wide("CAPS 大写锁定已开启");
            DrawTextW(
                hdc,
                cw.as_ptr(),
                -1,
                &mut cr,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            SelectObject(hdc, old_f);
            DeleteObject(c_font);
        } else if view.elevated_warning {
            let w_font = create_ui_font(sp(13).max(10), FW_NORMAL as i32);
            let old_f = SelectObject(hdc, w_font);
            SetTextColor(hdc, rgb(217, 155, 38));
            let mut wr = RECT {
                left: 0,
                top: status_top,
                right: w,
                bottom: status_top + sp(26),
            };
            let ww = to_wide("建议以管理员权限运行以拦截高权限窗口");
            DrawTextW(
                hdc,
                ww.as_ptr(),
                -1,
                &mut wr,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            SelectObject(hdc, old_f);
            DeleteObject(w_font);
        }
    }
}

unsafe fn draw_caret(hdc: HDC, x: i32, mid_y: i32, height: i32, color: COLORREF) {
    let half = height / 2;
    unsafe {
        let pen = CreatePen(PS_SOLID, 2, color);
        let op = SelectObject(hdc, pen);
        MoveToEx(hdc, x, mid_y - half, null_mut());
        LineTo(hdc, x, mid_y + half);
        SelectObject(hdc, op);
        DeleteObject(pen);
    }
}

unsafe fn create_clock_font(height: i32) -> HFONT {
    let face = to_wide("Segoe UI Light");
    unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            FW_LIGHT as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            DEFAULT_PITCH as u32,
            face.as_ptr(),
        )
    }
}

unsafe fn create_ui_font(height: i32, weight: i32) -> HFONT {
    let face = to_wide("Microsoft YaHei UI");
    unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            DEFAULT_PITCH as u32,
            face.as_ptr(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Graphics::Gdi::{GetDC, GetDIBits, ReleaseDC};

    #[test]
    fn enumerate_monitors_returns_at_least_one_primary_first() {
        let monitors = enumerate_monitors();
        assert!(!monitors.is_empty());
        assert!(monitors[0].is_primary);
        for m in &monitors {
            assert!(m.width > 0 && m.height > 0);
        }
    }

    #[test]
    fn filter_overlay_monitors_excludes_virtual_display_and_prefers_original_primary() {
        let monitors = vec![
            MonitorDesc {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                dpi: 96,
                is_primary: true,
                device_name: r"\\.\DISPLAY3".to_string(),
            },
            MonitorDesc {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
                dpi: 96,
                is_primary: false,
                device_name: r"\\.\DISPLAY1".to_string(),
            },
            MonitorDesc {
                x: 3840,
                y: 0,
                width: 1080,
                height: 1920,
                dpi: 96,
                is_primary: false,
                device_name: r"\\.\DISPLAY2".to_string(),
            },
        ];

        let filtered = filter_overlay_monitors(
            monitors,
            &[r"\\.\display3".to_string()],
            Some(r"\\.\DISPLAY1"),
        );
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].device_name, r"\\.\DISPLAY1");
        assert!(filtered[0].is_primary);
        assert_eq!(filtered[1].device_name, r"\\.\DISPLAY2");
        assert!(!filtered[1].is_primary);
    }

    #[test]
    fn backdrop_bounded_cache_hits_promotes_and_evicts_oldest() {
        let mut cache: Vec<(u32, i32)> = Vec::new();
        assert_eq!(insert_bounded_cache(&mut cache, 1, 10, 2), None);
        assert_eq!(insert_bounded_cache(&mut cache, 2, 20, 2), None);
        // 命中 key=1 会提升为最新，随后插入 key=3 应淘汰 key=2
        assert_eq!(insert_bounded_cache(&mut cache, 1, 11, 2), Some(10));
        assert_eq!(insert_bounded_cache(&mut cache, 3, 30, 2), Some(20));
        assert_eq!(cache, vec![(1, 11), (3, 30)]);
    }

    #[test]
    fn screen_layout_fits_both_landscape_primary_and_portrait_secondary() {
        let primary = compute_standby_layout(1920, 1080, 1.0, true);
        assert!(primary.clock_zone.left > 0 && primary.clock_zone.right < 1920);
        assert!(primary.input_zone.top > primary.clock_zone.bottom);
        assert!(primary.input_zone.bottom < 1080);

        let portrait = compute_standby_layout(1080, 1920, 1.0, false);
        assert_eq!(portrait.center_x, 540);
        assert!(portrait.clock_zone.top > portrait.lock_top);
        assert!(portrait.clock_zone.bottom < 1920);
    }

    #[test]
    fn all_five_backgrounds_render_distinct_non_flat_graphics() {
        let screen_dc = unsafe { GetDC(null_mut()) };
        assert!(!screen_dc.is_null());

        let mut samples = Vec::new();
        for bg in LockBackground::ALL {
            let mut pixels = vec![0u32; 320 * 180];
            render_background_pixels(&mut pixels, 320, 180, bg, true);
            let min_px = *pixels.iter().min().unwrap();
            let max_px = *pixels.iter().max().unwrap();
            assert_ne!(min_px, max_px, "{bg:?} background should not be flat");
            samples.push(pixels[320 * 60 + 160]);
        }
        // 确保 5 套背景并非同一份像素
        assert!(samples.iter().any(|&p| p != samples[0]));

        // 同时验证完整主副屏 DIB 构建路径正常
        let layout = compute_standby_layout(1920, 1080, 1.0, true);
        let bmp = unsafe {
            build_static_backdrop_bitmap(
                screen_dc,
                1920,
                1080,
                true,
                LockBackground::Aurora,
                &layout,
            )
        };
        assert!(!bmp.is_null());
        let dc = unsafe { CreateCompatibleDC(screen_dc) };
        let old = unsafe { SelectObject(dc, bmp) };
        let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = 1920;
        bmi.bmiHeader.biHeight = -1080;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        let mut buf = vec![0u8; 1920 * 1080 * 4];
        let rows = unsafe {
            GetDIBits(
                dc,
                bmp,
                0,
                1080,
                buf.as_mut_ptr().cast(),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        };
        assert_eq!(rows, 1080);

        unsafe {
            SelectObject(dc, old);
            DeleteDC(dc);
            DeleteObject(bmp);
            ReleaseDC(null_mut(), screen_dc);
        }
    }

    #[test]
    fn can_reuse_overlay_window_matches_device_size_dpi_and_role() {
        let base = MonitorDesc {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            dpi: 96,
            is_primary: true,
            device_name: r"\\.\DISPLAY1".to_string(),
        };
        let moved = MonitorDesc {
            x: 1920,
            y: 0,
            ..base.clone()
        };
        let resized = MonitorDesc {
            width: 2560,
            ..moved.clone()
        };
        let dpi_changed = MonitorDesc {
            dpi: 120,
            ..moved.clone()
        };
        let role_changed = MonitorDesc {
            is_primary: false,
            ..moved.clone()
        };
        let renamed = MonitorDesc {
            device_name: r"\\.\DISPLAY2".to_string(),
            ..moved.clone()
        };
        let empty_name = MonitorDesc {
            device_name: String::new(),
            ..base.clone()
        };
        assert!(can_reuse_overlay_window(&base, &moved));
        assert!(!can_reuse_overlay_window(&base, &resized));
        assert!(!can_reuse_overlay_window(&base, &dpi_changed));
        assert!(!can_reuse_overlay_window(&base, &role_changed));
        assert!(!can_reuse_overlay_window(&base, &renamed));
        assert!(!can_reuse_overlay_window(&empty_name, &moved));

        // 验证外部非预期 resize 钳制逻辑
        assert_eq!(
            clamp_external_overlay_resize(0, 2400, 1350, 1920, 1080, false),
            Some((1920, 1080))
        );
        assert_eq!(
            clamp_external_overlay_resize(SWP_NOSIZE, 2400, 1350, 1920, 1080, false),
            None
        );
        assert_eq!(
            clamp_external_overlay_resize(0, 2400, 1350, 1920, 1080, true),
            None
        );
        assert_eq!(
            clamp_external_overlay_resize(0, 1920, 1080, 1920, 1080, false),
            None
        );

        // 确认后台预热传入 null HDC 也能正常构建 DIB 位图
        let layout = compute_standby_layout(320, 180, 1.0, true);
        let bmp = unsafe {
            build_static_backdrop_bitmap(
                null_mut(),
                320,
                180,
                true,
                LockBackground::Starfield,
                &layout,
            )
        };
        assert!(!bmp.is_null());
        unsafe {
            let _ = DeleteObject(bmp);
        }
    }
}
