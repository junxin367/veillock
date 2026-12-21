//! VeilLock 方案 B 侧边栏工作台主控窗口（原生 Win32 双缓冲绘制，零第三方 UI 框架依赖）。
//! - 左侧清爽导航栏：品牌头 + 3 个标签页（锁屏总览 / 界面主题 / 安全设置）+ 底部防护状态胶囊 + 退出按钮；
//! - 右侧聚焦工作区：
//!   - 锁屏总览：主行动卡（就绪极光锁屏按钮 / 未就绪一键引导卡）+ 2 + 3 对称满铺圆角实时锁屏外观；
//!   - 界面主题：4 套精选原生主题（曜石暗夜 / 霜雪明净 / 翠微石墨 / 琥珀暖岩）+ 跟随 Windows 系统明暗开关；
//!   - 安全设置：修改解锁密码 / 运行环境自检 / 锁屏保持屏幕唤醒 / 开机自动启动。

use std::cell::RefCell;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreatePen, CreateRoundRectRgn, CreateSolidBrush,
    DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_LEFT, DT_RIGHT, DT_SINGLELINE, DT_VCENTER,
    DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint, FW_MEDIUM, FW_NORMAL, FW_SEMIBOLD,
    FillRect, GetStockObject, HBITMAP, HDC, HFONT, InvalidateRect, LineTo, MoveToEx, NULL_BRUSH,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, RoundRect, SRCCOPY, SelectClipRgn, SelectObject,
    SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DI_NORMAL, DefWindowProcW, DestroyWindow, DrawIconEx,
    GetClientRect, GetSystemMetrics, IDC_ARROW, IDC_HAND, LoadCursorW, PostMessageW,
    RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_RESTORE, SW_SHOW, SetCursor,
    SetForegroundWindow, SetWindowPos, ShowWindow, WM_CLOSE, WM_ERASEBKGND, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_SETCURSOR, WM_SETTINGCHANGE,
    WNDCLASSEXW, WS_CAPTION, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU,
};

use crate::config::{AppTheme, LockBackground};
use crate::keyboard_filter::KeyboardFilterStatus;
use crate::messages::{
    UI_ACTION_CHANGE_PASSWORD, UI_ACTION_CHECK_UPDATE, UI_ACTION_EXIT, UI_ACTION_LOCK_NOW,
    UI_ACTION_SELECT_BACKGROUND, UI_ACTION_SELECT_THEME, UI_ACTION_SELF_TEST,
    UI_ACTION_TOGGLE_AUTOSTART, UI_ACTION_TOGGLE_CAD_BLOCK, UI_ACTION_TOGGLE_FOLLOW_SYSTEM_THEME,
    UI_ACTION_TOGGLE_KEEP_AWAKE, WM_APP_UI_ACTION,
};
use crate::overlay::build_background_thumbnail_bitmap;
use crate::theme::{ThemePalette, resolve_effective_theme, rgb, set_active_ui_theme};
use crate::unlock_state::VK_ESCAPE;
use crate::updater::APP_VERSION;
use crate::win_util::{apply_window_chrome, load_app_icon, local_clock_strings, to_wide};

const MAIN_WND_CLASS: &str = "VeilLock_MainWindowClass";
const LOGICAL_W: i32 = 680;
const LOGICAL_H: i32 = 496;
const SIDEBAR_W: i32 = 186;

static MAIN_WND_CLASS_REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarTab {
    Overview,
    Appearance,
    Settings,
}

impl SidebarTab {
    const ALL: [SidebarTab; 3] = [
        SidebarTab::Overview,
        SidebarTab::Appearance,
        SidebarTab::Settings,
    ];

    const fn label(self) -> &'static str {
        match self {
            SidebarTab::Overview => "锁屏总览",
            SidebarTab::Appearance => "界面主题",
            SidebarTab::Settings => "安全设置",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MainWindowSnapshot {
    pub keep_awake: bool,
    pub autostart_enabled: bool,
    pub kbd_filter_status: KeyboardFilterStatus,
    pub kbd_filter_enabling: bool,
    pub update_busy: bool,
    pub background: LockBackground,
    pub app_theme: AppTheme,
    pub follow_system_theme: bool,
    pub hotkey_registered: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HitTarget {
    Nav(SidebarTab),
    ExitApp,
    HeroAction,
    Background(usize),
    ThemeCard(usize),
    ToggleFollowSystemTheme,
    ChangePassword,
    SelfTest,
    ToggleKeepAwake,
    ToggleAutostart,
    CheckUpdate,
}

struct CachedThumb {
    sizes: [(i32, i32); 5],
    bitmaps: [HBITMAP; 5],
}

impl Drop for CachedThumb {
    fn drop(&mut self) {
        for bmp in &mut self.bitmaps {
            if !bmp.is_null() {
                unsafe {
                    DeleteObject(*bmp);
                }
                *bmp = null_mut();
            }
        }
    }
}

struct MainWndState {
    owner_hwnd: HWND,
    snapshot: MainWindowSnapshot,
    active_tab: SidebarTab,
    applied_dark_chrome: bool,
    hovered: Option<HitTarget>,
    pressed: Option<HitTarget>,
    tracking_mouse: bool,
    thumbs: Option<CachedThumb>,
}

thread_local! {
    static MAIN_STATE: RefCell<Option<MainWndState>> = const { RefCell::new(None) };
}

pub struct MainControlWindow {
    hwnd: HWND,
}

impl MainControlWindow {
    pub fn create(owner_hwnd: HWND, initial: MainWindowSnapshot) -> Result<Self, String> {
        ensure_main_class_registered()?;
        let cls = to_wide(MAIN_WND_CLASS);
        let title = to_wide("VeilLock");
        let hinst = unsafe { GetModuleHandleW(null()) };
        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;

        let hwnd = unsafe {
            CreateWindowExW(
                0,
                cls.as_ptr(),
                title.as_ptr(),
                style,
                0,
                0,
                LOGICAL_W,
                LOGICAL_H,
                null_mut(),
                null_mut(),
                hinst,
                null(),
            )
        };
        if hwnd.is_null() {
            return Err("创建主控窗口失败".to_string());
        }

        let effective = resolve_effective_theme(initial.app_theme, initial.follow_system_theme);
        set_active_ui_theme(effective);
        let dark_chrome = !effective.is_light();
        apply_window_chrome(hwnd, dark_chrome);

        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        let scale = dpi as f32 / 96.0;
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: (LOGICAL_W as f32 * scale).round() as i32,
            bottom: (LOGICAL_H as f32 * scale).round() as i32,
        };
        unsafe {
            let _ = AdjustWindowRectExForDpi(&mut rect, style, 0, 0, dpi);
            let win_w = rect.right - rect.left;
            let win_h = rect.bottom - rect.top;
            let sx = GetSystemMetrics(SM_CXSCREEN);
            let sy = GetSystemMetrics(SM_CYSCREEN);
            let x = ((sx - win_w) / 2).max(20);
            let y = ((sy - win_h) / 2).max(20);
            SetWindowPos(hwnd, null_mut(), x, y, win_w, win_h, 0);
        }

        MAIN_STATE.with(|slot| {
            *slot.borrow_mut() = Some(MainWndState {
                owner_hwnd,
                snapshot: initial,
                active_tab: SidebarTab::Overview,
                applied_dark_chrome: dark_chrome,
                hovered: None,
                pressed: None,
                tracking_mouse: false,
                thumbs: None,
            });
        });

        Ok(Self { hwnd })
    }

    pub fn show_and_focus(&self) {
        if !self.hwnd.is_null() {
            unsafe {
                ShowWindow(self.hwnd, SW_RESTORE);
                ShowWindow(self.hwnd, SW_SHOW);
                let _ = SetForegroundWindow(self.hwnd);
                let _ = InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }

    pub fn hide(&self) {
        if !self.hwnd.is_null() {
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    pub fn update_snapshot(&self, snapshot: MainWindowSnapshot) {
        let mut chrome_to_apply: Option<bool> = None;
        let changed = MAIN_STATE.with(|slot| {
            if let Some(st) = slot.borrow_mut().as_mut() {
                let effective =
                    resolve_effective_theme(snapshot.app_theme, snapshot.follow_system_theme);
                set_active_ui_theme(effective);
                let want_dark = !effective.is_light();
                if st.applied_dark_chrome != want_dark {
                    st.applied_dark_chrome = want_dark;
                    chrome_to_apply = Some(want_dark);
                }
                if st.snapshot == snapshot && chrome_to_apply.is_none() {
                    return false;
                }
                st.snapshot = snapshot;
                true
            } else {
                false
            }
        });
        if let Some(dark) = chrome_to_apply {
            apply_window_chrome(self.hwnd, dark);
        }
        if changed && !self.hwnd.is_null() {
            unsafe {
                let _ = InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }
}

impl Drop for MainControlWindow {
    fn drop(&mut self) {
        MAIN_STATE.with(|slot| {
            *slot.borrow_mut() = None;
        });
        if !self.hwnd.is_null() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
            self.hwnd = null_mut();
        }
    }
}

#[derive(Clone, Copy)]
struct MainLayout {
    scale: f32,
    sidebar_right: i32,
    content_left: i32,
    content_right: i32,
    nav_items: [RECT; 3],
    status_pill: RECT,
    exit_btn: RECT,
    // Tab 0: Overview
    hero_card: RECT,
    bg_cards: [RECT; 5],
    // Tab 1: Appearance
    theme_cards: [RECT; 4],
    follow_sys_card: RECT,
    // Tab 2: Settings
    settings_panel: RECT,
    row_change_pwd: RECT,
    row_self_test: RECT,
    row_keep_awake: RECT,
    row_autostart: RECT,
    row_check_update: RECT,
    footer_rect: RECT,
}

fn compute_main_layout(width: i32, height: i32) -> MainLayout {
    let scale = (width as f32 / LOGICAL_W as f32)
        .min(height as f32 / LOGICAL_H as f32)
        .clamp(0.85, 3.0);
    let sp = |v: i32| ((v as f32) * scale).round() as i32;

    let sidebar_right = sp(SIDEBAR_W);
    let sb_pad = sp(14);
    let sb_inner_w = (sidebar_right - sb_pad * 2).max(sp(120));

    let nav_h = sp(38);
    let nav_gap = sp(6);
    let nav_top = sp(78);
    let nav_items = [
        RECT {
            left: sb_pad,
            top: nav_top,
            right: sb_pad + sb_inner_w,
            bottom: nav_top + nav_h,
        },
        RECT {
            left: sb_pad,
            top: nav_top + nav_h + nav_gap,
            right: sb_pad + sb_inner_w,
            bottom: nav_top + nav_h * 2 + nav_gap,
        },
        RECT {
            left: sb_pad,
            top: nav_top + (nav_h + nav_gap) * 2,
            right: sb_pad + sb_inner_w,
            bottom: nav_top + nav_h * 3 + nav_gap * 2,
        },
    ];

    let exit_h = sp(32);
    let exit_bottom = height - sp(20);
    let exit_btn = RECT {
        left: sb_pad,
        top: exit_bottom - exit_h,
        right: sb_pad + sb_inner_w,
        bottom: exit_bottom,
    };

    let pill_h = sp(28);
    let status_pill = RECT {
        left: sb_pad,
        top: exit_btn.top - sp(10) - pill_h,
        right: sb_pad + sb_inner_w,
        bottom: exit_btn.top - sp(10),
    };

    // 右侧主工作区
    let pad = sp(22);
    let content_left = sidebar_right + pad;
    let content_right = (width - pad).max(content_left + sp(260));
    let content_w = content_right - content_left;

    // Tab 0: 锁屏总览
    let hero_card = RECT {
        left: content_left,
        top: sp(22),
        right: content_right,
        bottom: sp(96),
    };

    let bg_gap = sp(11);
    let row1_top = sp(150);
    let row1_h = sp(122);
    let top_w = (content_w - bg_gap) / 2;
    let row2_top = row1_top + row1_h + bg_gap;
    let row2_h = sp(112);
    let bot_w = (content_w - bg_gap * 2) / 3;
    let bg_cards = [
        RECT {
            left: content_left,
            top: row1_top,
            right: content_left + top_w,
            bottom: row1_top + row1_h,
        },
        RECT {
            left: content_left + top_w + bg_gap,
            top: row1_top,
            right: content_right,
            bottom: row1_top + row1_h,
        },
        RECT {
            left: content_left,
            top: row2_top,
            right: content_left + bot_w,
            bottom: row2_top + row2_h,
        },
        RECT {
            left: content_left + bot_w + bg_gap,
            top: row2_top,
            right: content_left + bot_w * 2 + bg_gap,
            bottom: row2_top + row2_h,
        },
        RECT {
            left: content_left + (bot_w + bg_gap) * 2,
            top: row2_top,
            right: content_right,
            bottom: row2_top + row2_h,
        },
    ];

    // Tab 1: 界面主题（2 x 2 选卡 + 跟随系统明暗开关）
    let th_gap = sp(12);
    let th_w = (content_w - th_gap) / 2;
    let th_h = sp(82);
    let th_r1 = sp(82);
    let th_r2 = th_r1 + th_h + th_gap;
    let theme_cards = [
        RECT {
            left: content_left,
            top: th_r1,
            right: content_left + th_w,
            bottom: th_r1 + th_h,
        },
        RECT {
            left: content_left + th_w + th_gap,
            top: th_r1,
            right: content_right,
            bottom: th_r1 + th_h,
        },
        RECT {
            left: content_left,
            top: th_r2,
            right: content_left + th_w,
            bottom: th_r2 + th_h,
        },
        RECT {
            left: content_left + th_w + th_gap,
            top: th_r2,
            right: content_right,
            bottom: th_r2 + th_h,
        },
    ];
    let follow_sys_card = RECT {
        left: content_left,
        top: th_r2 + th_h + sp(18),
        right: content_right,
        bottom: th_r2 + th_h + sp(18) + sp(68),
    };

    // Tab 2: 安全设置（5 行圆角设置面板）
    let panel_top = sp(82);
    let row_h = sp(64);
    let settings_panel = RECT {
        left: content_left,
        top: panel_top,
        right: content_right,
        bottom: panel_top + row_h * 5,
    };
    let row_change_pwd = RECT {
        left: content_left,
        top: panel_top,
        right: content_right,
        bottom: panel_top + row_h,
    };
    let row_self_test = RECT {
        left: content_left,
        top: panel_top + row_h,
        right: content_right,
        bottom: panel_top + row_h * 2,
    };
    let row_keep_awake = RECT {
        left: content_left,
        top: panel_top + row_h * 2,
        right: content_right,
        bottom: panel_top + row_h * 3,
    };
    let row_autostart = RECT {
        left: content_left,
        top: panel_top + row_h * 3,
        right: content_right,
        bottom: panel_top + row_h * 4,
    };
    let row_check_update = RECT {
        left: content_left,
        top: panel_top + row_h * 4,
        right: content_right,
        bottom: panel_top + row_h * 5,
    };

    let footer_rect = RECT {
        left: content_left,
        top: exit_btn.top,
        right: content_right,
        bottom: exit_btn.bottom,
    };

    MainLayout {
        scale,
        sidebar_right,
        content_left,
        content_right,
        nav_items,
        status_pill,
        exit_btn,
        hero_card,
        bg_cards,
        theme_cards,
        follow_sys_card,
        settings_panel,
        row_change_pwd,
        row_self_test,
        row_keep_awake,
        row_autostart,
        row_check_update,
        footer_rect,
    }
}

fn pt_in_rect(rc: RECT, x: i32, y: i32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

fn hit_test(layout: &MainLayout, active_tab: SidebarTab, x: i32, y: i32) -> Option<HitTarget> {
    for (i, &rc) in layout.nav_items.iter().enumerate() {
        if pt_in_rect(rc, x, y) {
            return Some(HitTarget::Nav(SidebarTab::ALL[i]));
        }
    }
    if pt_in_rect(layout.exit_btn, x, y) {
        return Some(HitTarget::ExitApp);
    }
    match active_tab {
        SidebarTab::Overview => {
            if pt_in_rect(layout.hero_card, x, y) {
                return Some(HitTarget::HeroAction);
            }
            for (idx, &rc) in layout.bg_cards.iter().enumerate() {
                if pt_in_rect(rc, x, y) {
                    return Some(HitTarget::Background(idx));
                }
            }
        }
        SidebarTab::Appearance => {
            for (idx, &rc) in layout.theme_cards.iter().enumerate() {
                if pt_in_rect(rc, x, y) {
                    return Some(HitTarget::ThemeCard(idx));
                }
            }
            if pt_in_rect(layout.follow_sys_card, x, y) {
                return Some(HitTarget::ToggleFollowSystemTheme);
            }
        }
        SidebarTab::Settings => {
            if pt_in_rect(layout.row_change_pwd, x, y) {
                return Some(HitTarget::ChangePassword);
            }
            if pt_in_rect(layout.row_self_test, x, y) {
                return Some(HitTarget::SelfTest);
            }
            if pt_in_rect(layout.row_keep_awake, x, y) {
                return Some(HitTarget::ToggleKeepAwake);
            }
            if pt_in_rect(layout.row_autostart, x, y) {
                return Some(HitTarget::ToggleAutostart);
            }
            if pt_in_rect(layout.row_check_update, x, y) {
                return Some(HitTarget::CheckUpdate);
            }
        }
    }
    None
}

fn unpack_xy(l_param: LPARAM) -> (i32, i32) {
    let x = (l_param as i32) as i16 as i32;
    let y = ((l_param as i32) >> 16) as i16 as i32;
    (x, y)
}

unsafe extern "system" fn main_wnd_proc(
    hwnd: HWND,
    msg: u32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_CLOSE => {
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
            0
        }
        WM_KEYDOWN => {
            if w_param as u32 == VK_ESCAPE {
                unsafe {
                    ShowWindow(hwnd, SW_HIDE);
                }
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
        }
        WM_SETTINGCHANGE => {
            // 系统明暗模式切换时，若开启了「跟随系统明暗」，实时刷新界面配色与标题栏
            let mut chrome_to_apply: Option<bool> = None;
            let need_redraw = MAIN_STATE.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut()
                    && st.snapshot.follow_system_theme
                {
                    let eff = resolve_effective_theme(
                        st.snapshot.app_theme,
                        st.snapshot.follow_system_theme,
                    );
                    set_active_ui_theme(eff);
                    let want_dark = !eff.is_light();
                    if st.applied_dark_chrome != want_dark {
                        st.applied_dark_chrome = want_dark;
                        chrome_to_apply = Some(want_dark);
                    }
                    return true;
                }
                false
            });
            if let Some(dark) = chrome_to_apply {
                apply_window_chrome(hwnd, dark);
            }
            if need_redraw {
                unsafe {
                    let _ = InvalidateRect(hwnd, null(), 0);
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
        }
        WM_SETCURSOR => {
            let is_hovering = MAIN_STATE.with(|s| {
                s.borrow().as_ref().is_some_and(|st| {
                    st.hovered.is_some()
                        && !(st.hovered == Some(HitTarget::HeroAction)
                            && st.snapshot.kbd_filter_enabling)
                        && !(st.hovered == Some(HitTarget::CheckUpdate) && st.snapshot.update_busy)
                })
            });
            if (l_param & 0xFFFF) == 1 && is_hovering {
                unsafe {
                    SetCursor(LoadCursorW(null_mut(), IDC_HAND));
                }
                return 1;
            }
            unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
        }
        WM_MOUSEMOVE => {
            let (x, y) = unpack_xy(l_param);
            let layout = current_layout(hwnd);
            let need_redraw = MAIN_STATE.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    if !st.tracking_mouse {
                        st.tracking_mouse = true;
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        unsafe {
                            let _ = TrackMouseEvent(&mut tme);
                        }
                    }
                    let next = hit_test(&layout, st.active_tab, x, y);
                    if st.hovered != next {
                        st.hovered = next;
                        return true;
                    }
                }
                false
            });
            if need_redraw {
                unsafe {
                    let _ = InvalidateRect(hwnd, null(), 0);
                }
            }
            0
        }
        WM_MOUSELEAVE => {
            let need_redraw = MAIN_STATE.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    st.tracking_mouse = false;
                    let had = st.hovered.is_some() || st.pressed.is_some();
                    st.hovered = None;
                    st.pressed = None;
                    return had;
                }
                false
            });
            if need_redraw {
                unsafe {
                    let _ = InvalidateRect(hwnd, null(), 0);
                }
            }
            0
        }
        WM_LBUTTONDOWN => {
            let (x, y) = unpack_xy(l_param);
            let layout = current_layout(hwnd);
            let need_redraw = MAIN_STATE.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    let hit = hit_test(&layout, st.active_tab, x, y);
                    if st.pressed != hit {
                        st.pressed = hit;
                        return true;
                    }
                }
                false
            });
            if need_redraw {
                unsafe {
                    let _ = InvalidateRect(hwnd, null(), 0);
                }
            }
            0
        }
        WM_LBUTTONUP => {
            let (x, y) = unpack_xy(l_param);
            let layout = current_layout(hwnd);
            let trigger = MAIN_STATE.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    let pressed = st.pressed.take();
                    let released = hit_test(&layout, st.active_tab, x, y);
                    if let Some(target) = pressed
                        && released == Some(target)
                    {
                        if let HitTarget::Nav(tab) = target {
                            st.active_tab = tab;
                            st.hovered = hit_test(&layout, st.active_tab, x, y);
                            return None;
                        }
                        return Some((
                            st.owner_hwnd,
                            target,
                            st.snapshot.kbd_filter_status.is_ready(),
                            st.snapshot.kbd_filter_enabling,
                            st.snapshot.update_busy,
                        ));
                    }
                }
                None
            });
            unsafe {
                let _ = InvalidateRect(hwnd, null(), 0);
            }
            if let Some((owner, target, ready, enabling, update_busy)) = trigger
                && !owner.is_null()
            {
                let action_pair = match target {
                    HitTarget::Nav(_) => None,
                    HitTarget::HeroAction => {
                        if enabling {
                            None
                        } else if ready {
                            Some((UI_ACTION_LOCK_NOW, 0))
                        } else {
                            Some((UI_ACTION_TOGGLE_CAD_BLOCK, 0))
                        }
                    }
                    HitTarget::Background(idx) => Some((UI_ACTION_SELECT_BACKGROUND, idx as isize)),
                    HitTarget::ThemeCard(idx) => Some((UI_ACTION_SELECT_THEME, idx as isize)),
                    HitTarget::ToggleFollowSystemTheme => {
                        Some((UI_ACTION_TOGGLE_FOLLOW_SYSTEM_THEME, 0))
                    }
                    HitTarget::ChangePassword => Some((UI_ACTION_CHANGE_PASSWORD, 0)),
                    HitTarget::SelfTest => Some((UI_ACTION_SELF_TEST, 0)),
                    HitTarget::ToggleKeepAwake => Some((UI_ACTION_TOGGLE_KEEP_AWAKE, 0)),
                    HitTarget::ToggleAutostart => Some((UI_ACTION_TOGGLE_AUTOSTART, 0)),
                    HitTarget::CheckUpdate => {
                        if update_busy {
                            None
                        } else {
                            Some((UI_ACTION_CHECK_UPDATE, 0))
                        }
                    }
                    HitTarget::ExitApp => Some((UI_ACTION_EXIT, 0)),
                };
                if let Some((action, arg)) = action_pair {
                    unsafe {
                        let _ = PostMessageW(owner, WM_APP_UI_ACTION, action, arg);
                    }
                }
            }
            0
        }
        WM_PAINT => {
            paint_main_window(hwnd);
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) },
    }
}

fn current_layout(hwnd: HWND) -> MainLayout {
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: LOGICAL_W,
        bottom: LOGICAL_H,
    };
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    compute_main_layout((rc.right - rc.left).max(460), (rc.bottom - rc.top).max(360))
}

fn paint_main_window(hwnd: HWND) {
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: LOGICAL_W,
        bottom: LOGICAL_H,
    };
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let w = (rc.right - rc.left).max(460);
    let h = (rc.bottom - rc.top).max(360);
    let layout = compute_main_layout(w, h);

    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        if hdc.is_null() {
            return;
        }

        let mem_dc = CreateCompatibleDC(hdc);
        let mem_bmp = CreateCompatibleBitmap(hdc, w, h);
        if !mem_dc.is_null() && !mem_bmp.is_null() {
            let old_bmp = SelectObject(mem_dc, mem_bmp);
            MAIN_STATE.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    ensure_thumbs_cached(st, mem_dc, &layout);
                    draw_main_surface(mem_dc, w, h, &layout, st);
                }
            });
            let _ = BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
            SelectObject(mem_dc, old_bmp);
        }
        if !mem_bmp.is_null() {
            DeleteObject(mem_bmp);
        }
        if !mem_dc.is_null() {
            DeleteDC(mem_dc);
        }

        EndPaint(hwnd, &ps);
    }
}

fn ensure_thumbs_cached(st: &mut MainWndState, hdc: HDC, layout: &MainLayout) {
    let mut target_sizes = [(0i32, 0i32); 5];
    for (i, rc) in layout.bg_cards.iter().enumerate() {
        target_sizes[i] = ((rc.right - rc.left).max(40), (rc.bottom - rc.top).max(28));
    }
    if let Some(existing) = st.thumbs.as_ref()
        && existing.sizes == target_sizes
    {
        return;
    }
    let mut bitmaps = [null_mut(); 5];
    for (i, bg) in LockBackground::ALL.iter().enumerate() {
        let (tw, th) = target_sizes[i];
        bitmaps[i] = build_background_thumbnail_bitmap(hdc, tw, th, *bg);
    }
    st.thumbs = Some(CachedThumb {
        sizes: target_sizes,
        bitmaps,
    });
}

struct DrawFonts {
    brand: HFONT,
    sec: HFONT,
    row_title: HFONT,
    sub: HFONT,
    badge: HFONT,
    cta: HFONT,
    mini_clock: HFONT,
}

impl DrawFonts {
    unsafe fn new(scale: f32) -> Self {
        let sp = |v: i32| ((v as f32) * scale).round() as i32;
        unsafe {
            Self {
                brand: create_font(sp(17).max(13), FW_SEMIBOLD as i32),
                sec: create_font(sp(15).max(12), FW_SEMIBOLD as i32),
                row_title: create_font(sp(14).max(11), FW_MEDIUM as i32),
                sub: create_font(sp(12).max(10), FW_NORMAL as i32),
                badge: create_font(sp(11).max(10), FW_MEDIUM as i32),
                cta: create_font(sp(16).max(12), FW_SEMIBOLD as i32),
                mini_clock: create_font(sp(20).max(13), FW_NORMAL as i32),
            }
        }
    }

    unsafe fn destroy(self) {
        unsafe {
            DeleteObject(self.brand);
            DeleteObject(self.sec);
            DeleteObject(self.row_title);
            DeleteObject(self.sub);
            DeleteObject(self.badge);
            DeleteObject(self.cta);
            DeleteObject(self.mini_clock);
        }
    }
}

unsafe fn draw_main_surface(hdc: HDC, w: i32, h: i32, layout: &MainLayout, st: &MainWndState) {
    let sp = |v: i32| ((v as f32) * layout.scale).round() as i32;
    let effective_theme =
        resolve_effective_theme(st.snapshot.app_theme, st.snapshot.follow_system_theme);
    let pal = ThemePalette::for_theme(effective_theme);
    let fonts = unsafe { DrawFonts::new(layout.scale) };

    unsafe {
        // 1. 右侧主工作区底色 + 顶部柔和渐变光晕
        let bg_brush = CreateSolidBrush(pal.win_bg);
        let right_bg = RECT {
            left: layout.sidebar_right,
            top: 0,
            right: w,
            bottom: h,
        };
        FillRect(hdc, &right_bg, bg_brush);
        DeleteObject(bg_brush);

        draw_vertical_gradient(
            hdc,
            RECT {
                left: layout.sidebar_right,
                top: 0,
                right: w,
                bottom: sp(160),
            },
            pal.glow_top,
            pal.glow_bot,
        );

        // 2. 左侧导航侧边栏底色与分割线
        let sb_brush = CreateSolidBrush(pal.sidebar_bg);
        let sb_rc = RECT {
            left: 0,
            top: 0,
            right: layout.sidebar_right,
            bottom: h,
        };
        FillRect(hdc, &sb_rc, sb_brush);
        DeleteObject(sb_brush);

        let div_pen = CreatePen(PS_SOLID, 1, pal.divider);
        let old_p = SelectObject(hdc, div_pen);
        MoveToEx(hdc, layout.sidebar_right, 0, null_mut());
        LineTo(hdc, layout.sidebar_right, h);
        SelectObject(hdc, old_p);
        DeleteObject(div_pen);

        SetBkMode(hdc, TRANSPARENT as i32);
        let old_font = SelectObject(hdc, fonts.brand);

        draw_sidebar(hdc, layout, st, &pal, &fonts);

        match st.active_tab {
            SidebarTab::Overview => draw_overview_tab(hdc, layout, st, &pal, &fonts),
            SidebarTab::Appearance => {
                draw_appearance_tab(hdc, layout, st, effective_theme, &pal, &fonts)
            }
            SidebarTab::Settings => draw_settings_tab(hdc, layout, st, &pal, &fonts),
        }

        // 右侧统一底部说明（与左侧退出按钮基线对齐）
        SelectObject(hdc, fonts.sub);
        SetTextColor(hdc, pal.muted);
        let mut foot = layout.footer_rect;
        let foot_w = to_wide("关闭窗口隐藏至系统托盘 · 双击托盘图标再次打开");
        DrawTextW(
            hdc,
            foot_w.as_ptr(),
            -1,
            &mut foot,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        SelectObject(hdc, old_font);
        fonts.destroy();
    }
}

unsafe fn draw_sidebar(
    hdc: HDC,
    layout: &MainLayout,
    st: &MainWndState,
    pal: &ThemePalette,
    fonts: &DrawFonts,
) {
    let sp = |v: i32| ((v as f32) * layout.scale).round() as i32;
    unsafe {
        // 品牌 Logo 与名称
        let icon_sz = sp(36);
        let icon = load_app_icon(icon_sz, icon_sz);
        if !icon.is_null() {
            let _ = DrawIconEx(
                hdc,
                sp(18),
                sp(20),
                icon,
                icon_sz,
                icon_sz,
                0,
                null_mut(),
                DI_NORMAL,
            );
        }

        SelectObject(hdc, fonts.brand);
        SetTextColor(hdc, pal.text);
        let mut title_rc = RECT {
            left: sp(62),
            top: sp(19),
            right: layout.sidebar_right - sp(10),
            bottom: sp(40),
        };
        let title_w = to_wide("VeilLock");
        DrawTextW(
            hdc,
            title_w.as_ptr(),
            -1,
            &mut title_rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        SelectObject(hdc, fonts.badge);
        SetTextColor(hdc, pal.subtext);
        let mut sub_rc = RECT {
            left: sp(62),
            top: sp(40),
            right: layout.sidebar_right - sp(10),
            bottom: sp(57),
        };
        let sub_w = to_wide("多屏隐私锁屏");
        DrawTextW(
            hdc,
            sub_w.as_ptr(),
            -1,
            &mut sub_rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        // 3 个导航标签页
        for (i, tab) in SidebarTab::ALL.iter().enumerate() {
            let rc = layout.nav_items[i];
            let active = st.active_tab == *tab;
            let hovered = st.hovered == Some(HitTarget::Nav(*tab));
            let pressed = st.pressed == Some(HitTarget::Nav(*tab));

            if active {
                draw_rounded_rect(
                    hdc,
                    rc.left,
                    rc.top,
                    rc.right,
                    rc.bottom,
                    sp(10) * 2,
                    pal.accent_soft_bg,
                    pal.accent_soft_bg,
                    1,
                );
                // 左侧精致强调指示条
                let bar_w = sp(3).max(3);
                let bar_h = sp(18);
                let bar_y = (rc.top + rc.bottom - bar_h) / 2;
                draw_rounded_rect(
                    hdc,
                    rc.left + sp(4),
                    bar_y,
                    rc.left + sp(4) + bar_w,
                    bar_y + bar_h,
                    bar_w,
                    pal.accent_border,
                    pal.accent_border,
                    1,
                );
            } else if pressed || hovered {
                let bg = if pressed {
                    pal.surface_press
                } else {
                    pal.surface_hover
                };
                draw_rounded_rect(
                    hdc,
                    rc.left,
                    rc.top,
                    rc.right,
                    rc.bottom,
                    sp(10) * 2,
                    bg,
                    bg,
                    1,
                );
            }

            let dot_col = if active { pal.accent_border } else { pal.muted };
            draw_circle(
                hdc,
                rc.left + sp(18),
                (rc.top + rc.bottom) / 2,
                sp(3).max(3),
                dot_col,
            );

            SelectObject(hdc, fonts.row_title);
            SetTextColor(
                hdc,
                if active {
                    pal.accent_soft_text
                } else if hovered {
                    pal.text
                } else {
                    pal.subtext
                },
            );
            let mut tr = RECT {
                left: rc.left + sp(30),
                top: rc.top,
                right: rc.right - sp(8),
                bottom: rc.bottom,
            };
            let label_w = to_wide(tab.label());
            DrawTextW(
                hdc,
                label_w.as_ptr(),
                -1,
                &mut tr,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
        }

        // 底部防护状态胶囊
        let (pb_col, pp_col, pt_col, dot_col, p_text) = if st.snapshot.kbd_filter_enabling {
            (
                pal.accent_soft_bg,
                pal.accent_border,
                pal.accent_soft_text,
                pal.accent_border,
                "正在配置...",
            )
        } else if st.snapshot.kbd_filter_status.is_ready() {
            (pal.ok_bg, pal.ok_bd, pal.ok_text, pal.ok_dot, "防护已就绪")
        } else if st.snapshot.kbd_filter_status == KeyboardFilterStatus::InstalledStopped {
            (
                pal.warn_bg,
                pal.warn_bd,
                pal.warn_text,
                pal.warn_dot,
                "待重启生效",
            )
        } else {
            (
                pal.warn_bg,
                pal.warn_bd,
                pal.warn_text,
                pal.warn_dot,
                "待开启防护",
            )
        };
        let prc = layout.status_pill;
        draw_rounded_rect(
            hdc,
            prc.left,
            prc.top,
            prc.right,
            prc.bottom,
            prc.bottom - prc.top,
            pb_col,
            pp_col,
            1,
        );
        draw_circle(
            hdc,
            prc.left + sp(34),
            (prc.top + prc.bottom) / 2,
            sp(4).max(3),
            dot_col,
        );
        SelectObject(hdc, fonts.badge);
        SetTextColor(hdc, pt_col);
        let mut ptxt_rc = RECT {
            left: prc.left + sp(44),
            top: prc.top,
            right: prc.right - sp(12),
            bottom: prc.bottom,
        };
        let pw = to_wide(p_text);
        DrawTextW(
            hdc,
            pw.as_ptr(),
            -1,
            &mut ptxt_rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        // 底部退出程序按钮
        let exit_hover = st.hovered == Some(HitTarget::ExitApp);
        let exit_press = st.pressed == Some(HitTarget::ExitApp);
        let (eb, ep, et) = if exit_press {
            (pal.exit_press_bg, pal.exit_press_bd, pal.exit_press_text)
        } else if exit_hover {
            (pal.exit_hover_bg, pal.exit_hover_bd, pal.exit_hover_text)
        } else {
            (pal.exit_bg, pal.exit_bd, pal.exit_text)
        };
        draw_rounded_rect(
            hdc,
            layout.exit_btn.left,
            layout.exit_btn.top,
            layout.exit_btn.right,
            layout.exit_btn.bottom,
            sp(10),
            eb,
            ep,
            1,
        );
        SelectObject(hdc, fonts.sub);
        SetTextColor(hdc, et);
        let mut ex_rc = layout.exit_btn;
        let ex_w = to_wide("退出程序");
        DrawTextW(
            hdc,
            ex_w.as_ptr(),
            -1,
            &mut ex_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
    }
}

unsafe fn draw_overview_tab(
    hdc: HDC,
    layout: &MainLayout,
    st: &MainWndState,
    pal: &ThemePalette,
    fonts: &DrawFonts,
) {
    let sp = |v: i32| ((v as f32) * layout.scale).round() as i32;
    let (clock_now, _) = local_clock_strings();

    unsafe {
        draw_hero_section(hdc, layout.hero_card, layout.scale, st, pal, fonts);

        // 锁屏外观分区头
        SelectObject(hdc, fonts.sec);
        SetTextColor(hdc, pal.text);
        let mut head_rc = RECT {
            left: layout.content_left,
            top: sp(118),
            right: (layout.content_left + layout.content_right) / 2,
            bottom: sp(140),
        };
        let head_w = to_wide("锁屏外观");
        DrawTextW(
            hdc,
            head_w.as_ptr(),
            -1,
            &mut head_rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        SelectObject(hdc, fonts.sub);
        SetTextColor(hdc, pal.accent_soft_text);
        let mut cur_rc = RECT {
            left: (layout.content_left + layout.content_right) / 2,
            top: sp(118),
            right: layout.content_right,
            bottom: sp(140),
        };
        let cur_w = to_wide(&format!("已选 · {}", st.snapshot.background.display_name()));
        DrawTextW(
            hdc,
            cur_w.as_ptr(),
            -1,
            &mut cur_rc,
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
        );

        // 2 + 3 对称满铺圆角主题预览卡
        let thumb_dc = CreateCompatibleDC(hdc);
        let card_radius = sp(11);
        for (i, bg) in LockBackground::ALL.iter().enumerate() {
            let rc = layout.bg_cards[i];
            let cw = rc.right - rc.left;
            let ch = rc.bottom - rc.top;
            let selected = st.snapshot.background == *bg;
            let hovered = st.hovered == Some(HitTarget::Background(i));

            let clip_rgn = CreateRoundRectRgn(
                rc.left,
                rc.top,
                rc.right + 1,
                rc.bottom + 1,
                card_radius * 2,
                card_radius * 2,
            );
            SelectClipRgn(hdc, clip_rgn);

            if !thumb_dc.is_null()
                && let Some(thumbs) = st.thumbs.as_ref()
                && !thumbs.bitmaps[i].is_null()
            {
                let old_tb = SelectObject(thumb_dc, thumbs.bitmaps[i]);
                let _ = BitBlt(hdc, rc.left, rc.top, cw, ch, thumb_dc, 0, 0, SRCCOPY);
                SelectObject(thumb_dc, old_tb);
            }

            let strip_h = sp(26);
            let strip_brush = CreateSolidBrush(rgb(13, 18, 30));
            let strip_rc = RECT {
                left: rc.left,
                top: rc.bottom - strip_h,
                right: rc.right,
                bottom: rc.bottom,
            };
            FillRect(hdc, &strip_rc, strip_brush);
            DeleteObject(strip_brush);

            SelectObject(hdc, fonts.mini_clock);
            SetTextColor(hdc, rgb(241, 245, 249));
            let mut mc_rc = RECT {
                left: rc.left,
                top: rc.top + sp(4),
                right: rc.right,
                bottom: rc.bottom - strip_h,
            };
            let mc_w = to_wide(&clock_now);
            DrawTextW(
                hdc,
                mc_w.as_ptr(),
                -1,
                &mut mc_rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );

            SelectObject(hdc, fonts.sub);
            SetTextColor(
                hdc,
                if selected {
                    rgb(248, 250, 252)
                } else {
                    rgb(180, 194, 214)
                },
            );
            let mut lbl_rc = strip_rc;
            let lbl_w = to_wide(bg.display_name());
            DrawTextW(
                hdc,
                lbl_w.as_ptr(),
                -1,
                &mut lbl_rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );

            SelectClipRgn(hdc, null_mut());
            DeleteObject(clip_rgn);

            let (ar, ag, ab) = bg.accent_rgb();
            let (border_col, border_w) = if selected {
                (rgb(ar, ag, ab), 2)
            } else if hovered {
                (pal.border_hover, 1)
            } else {
                (pal.border, 1)
            };
            draw_rounded_border(hdc, rc, card_radius * 2, border_col, border_w);

            if selected {
                let badge_r = sp(8).max(7);
                let cx = rc.right - sp(15);
                let cy = rc.top + sp(15);
                draw_circle(hdc, cx, cy, badge_r, rgb(ar, ag, ab));
                SelectObject(hdc, fonts.badge);
                SetTextColor(hdc, rgb(10, 15, 26));
                let mut chk_rc = RECT {
                    left: cx - badge_r,
                    top: cy - badge_r,
                    right: cx + badge_r,
                    bottom: cy + badge_r,
                };
                let chk_w = to_wide("✓");
                DrawTextW(
                    hdc,
                    chk_w.as_ptr(),
                    -1,
                    &mut chk_rc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
        }
        if !thumb_dc.is_null() {
            DeleteDC(thumb_dc);
        }
    }
}

unsafe fn draw_appearance_tab(
    hdc: HDC,
    layout: &MainLayout,
    st: &MainWndState,
    effective_theme: AppTheme,
    pal: &ThemePalette,
    fonts: &DrawFonts,
) {
    let sp = |v: i32| ((v as f32) * layout.scale).round() as i32;
    unsafe {
        // 标题与说明
        SelectObject(hdc, fonts.sec);
        SetTextColor(hdc, pal.text);
        let mut h_rc = RECT {
            left: layout.content_left,
            top: sp(22),
            right: (layout.content_left + layout.content_right) / 2 + sp(40),
            bottom: sp(46),
        };
        let h_w = to_wide("程序界面主题");
        DrawTextW(
            hdc,
            h_w.as_ptr(),
            -1,
            &mut h_rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        SelectObject(hdc, fonts.sub);
        SetTextColor(hdc, pal.accent_soft_text);
        let mut cur_rc = RECT {
            left: (layout.content_left + layout.content_right) / 2,
            top: sp(22),
            right: layout.content_right,
            bottom: sp(46),
        };
        let cur_label = if st.snapshot.follow_system_theme {
            format!("跟随系统 · {}", effective_theme.display_name())
        } else {
            format!("当前 · {}", effective_theme.display_name())
        };
        let cur_w = to_wide(&cur_label);
        DrawTextW(
            hdc,
            cur_w.as_ptr(),
            -1,
            &mut cur_rc,
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
        );

        SetTextColor(hdc, pal.subtext);
        let mut desc_rc = RECT {
            left: layout.content_left,
            top: sp(48),
            right: layout.content_right,
            bottom: sp(68),
        };
        let desc_w = to_wide("即时生效，密码修改弹窗与标题栏将同步适配所选主题");
        DrawTextW(
            hdc,
            desc_w.as_ptr(),
            -1,
            &mut desc_rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        // 2 x 2 主题选卡
        for (i, theme) in AppTheme::ALL.iter().enumerate() {
            let rc = layout.theme_cards[i];
            let selected = st.snapshot.app_theme == *theme;
            let hovered = st.hovered == Some(HitTarget::ThemeCard(i));
            let pressed = st.pressed == Some(HitTarget::ThemeCard(i));

            let bg = if pressed {
                pal.surface_press
            } else if selected {
                pal.surface_2
            } else if hovered {
                pal.surface_hover
            } else {
                pal.surface
            };
            let (bd, bw) = if selected {
                (pal.accent_border, 2)
            } else if hovered {
                (pal.border_hover, 1)
            } else {
                (pal.border, 1)
            };
            draw_rounded_rect(
                hdc,
                rc.left,
                rc.top,
                rc.right,
                rc.bottom,
                sp(12) * 2,
                bg,
                bd,
                bw,
            );

            SelectObject(hdc, fonts.row_title);
            SetTextColor(hdc, pal.text);
            let mut tr = RECT {
                left: rc.left + sp(16),
                top: rc.top + sp(16),
                right: rc.right - sp(64),
                bottom: rc.top + sp(38),
            };
            let tw = to_wide(theme.display_name());
            DrawTextW(
                hdc,
                tw.as_ptr(),
                -1,
                &mut tr,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );

            SelectObject(hdc, fonts.sub);
            SetTextColor(hdc, pal.subtext);
            let mut sr = RECT {
                left: rc.left + sp(16),
                top: rc.top + sp(42),
                right: rc.right - sp(64),
                bottom: rc.bottom - sp(14),
            };
            let sw = to_wide(theme.subtitle());
            DrawTextW(
                hdc,
                sw.as_ptr(),
                -1,
                &mut sr,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );

            // 右侧双色色板徽标（底色 + 强调色）
            let (base_col, accent_col) = ThemePalette::swatch_colors(*theme);
            let cy = (rc.top + rc.bottom) / 2;
            let r_big = sp(11).max(9);
            let c1x = rc.right - sp(38);
            let c2x = rc.right - sp(22);
            draw_circle_with_border(hdc, c1x, cy, r_big, base_col, pal.border_hover);
            draw_circle_with_border(hdc, c2x, cy, r_big, accent_col, pal.surface);

            if selected {
                let badge_r = sp(7).max(6);
                let bx = rc.right - sp(13);
                let by = rc.top + sp(13);
                draw_circle(hdc, bx, by, badge_r, pal.accent_border);
                SelectObject(hdc, fonts.badge);
                SetTextColor(hdc, rgb(255, 255, 255));
                let mut chk_rc = RECT {
                    left: bx - badge_r,
                    top: by - badge_r,
                    right: bx + badge_r,
                    bottom: by + badge_r,
                };
                let chk_w = to_wide("✓");
                DrawTextW(
                    hdc,
                    chk_w.as_ptr(),
                    -1,
                    &mut chk_rc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
        }

        // 跟随 Windows 系统明暗开关卡
        let f_rc = layout.follow_sys_card;
        let f_hover = st.hovered == Some(HitTarget::ToggleFollowSystemTheme);
        let f_press = st.pressed == Some(HitTarget::ToggleFollowSystemTheme);
        let f_bg = if f_press {
            pal.surface_press
        } else if f_hover {
            pal.surface_hover
        } else {
            pal.surface
        };
        draw_rounded_rect(
            hdc,
            f_rc.left,
            f_rc.top,
            f_rc.right,
            f_rc.bottom,
            sp(12) * 2,
            f_bg,
            if f_hover {
                pal.border_hover
            } else {
                pal.border
            },
            1,
        );
        draw_action_row_content(
            hdc,
            f_rc,
            layout.scale,
            pal,
            fonts,
            "跟随 Windows 系统明暗自动切换",
            "系统浅色时自动切至「霜雪明净」，深色时沿用所选暗色主题",
            f_hover,
            Some(st.snapshot.follow_system_theme),
        );
    }
}

unsafe fn draw_settings_tab(
    hdc: HDC,
    layout: &MainLayout,
    st: &MainWndState,
    pal: &ThemePalette,
    fonts: &DrawFonts,
) {
    let sp = |v: i32| ((v as f32) * layout.scale).round() as i32;
    unsafe {
        SelectObject(hdc, fonts.sec);
        SetTextColor(hdc, pal.text);
        let mut h_rc = RECT {
            left: layout.content_left,
            top: sp(22),
            right: (layout.content_left + layout.content_right) / 2 + sp(30),
            bottom: sp(46),
        };
        let h_w = to_wide("日常与安全设置");
        DrawTextW(
            hdc,
            h_w.as_ptr(),
            -1,
            &mut h_rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        SelectObject(hdc, fonts.sub);
        SetTextColor(
            hdc,
            if st.snapshot.kbd_filter_status.is_ready() {
                pal.ok_text
            } else {
                pal.warn_text
            },
        );
        let mut status_rc = RECT {
            left: (layout.content_left + layout.content_right) / 2,
            top: sp(22),
            right: layout.content_right,
            bottom: sp(46),
        };
        let status_txt = if st.snapshot.kbd_filter_status.is_ready() {
            "系统按键防护已就绪"
        } else {
            "系统按键防护未就绪"
        };
        let status_w = to_wide(status_txt);
        DrawTextW(
            hdc,
            status_w.as_ptr(),
            -1,
            &mut status_rc,
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
        );

        SetTextColor(hdc, pal.subtext);
        let mut desc_rc = RECT {
            left: layout.content_left,
            top: sp(48),
            right: layout.content_right,
            bottom: sp(68),
        };
        let desc_w = to_wide("管理解锁密码、环境兼容性检测与系统启动行为");
        DrawTextW(
            hdc,
            desc_w.as_ptr(),
            -1,
            &mut desc_rc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        let panel_r = sp(13);
        draw_rounded_rect(
            hdc,
            layout.settings_panel.left,
            layout.settings_panel.top,
            layout.settings_panel.right,
            layout.settings_panel.bottom,
            panel_r * 2,
            pal.surface,
            pal.border,
            1,
        );

        let panel_clip = CreateRoundRectRgn(
            layout.settings_panel.left + 1,
            layout.settings_panel.top + 1,
            layout.settings_panel.right,
            layout.settings_panel.bottom,
            panel_r * 2,
            panel_r * 2,
        );
        SelectClipRgn(hdc, panel_clip);

        draw_panel_row(
            hdc,
            layout.row_change_pwd,
            layout.scale,
            pal,
            fonts,
            "修改解锁密码",
            "更改用于解除隐私锁屏的密码",
            st.hovered == Some(HitTarget::ChangePassword),
            st.pressed == Some(HitTarget::ChangePassword),
            None,
        );
        draw_divider(
            hdc,
            layout.row_change_pwd.left + sp(18),
            layout.row_change_pwd.right - sp(18),
            layout.row_change_pwd.bottom,
            pal.divider,
        );

        draw_panel_row(
            hdc,
            layout.row_self_test,
            layout.scale,
            pal,
            fonts,
            "运行环境自检",
            "验证防窥遮罩与远程操控兼容性",
            st.hovered == Some(HitTarget::SelfTest),
            st.pressed == Some(HitTarget::SelfTest),
            None,
        );
        draw_divider(
            hdc,
            layout.row_self_test.left + sp(18),
            layout.row_self_test.right - sp(18),
            layout.row_self_test.bottom,
            pal.divider,
        );

        draw_panel_row(
            hdc,
            layout.row_keep_awake,
            layout.scale,
            pal,
            fonts,
            "锁屏时保持屏幕唤醒",
            "避免锁屏期间系统自动休眠，解锁后恢复",
            st.hovered == Some(HitTarget::ToggleKeepAwake),
            st.pressed == Some(HitTarget::ToggleKeepAwake),
            Some(st.snapshot.keep_awake),
        );
        draw_divider(
            hdc,
            layout.row_keep_awake.left + sp(18),
            layout.row_keep_awake.right - sp(18),
            layout.row_keep_awake.bottom,
            pal.divider,
        );

        draw_panel_row(
            hdc,
            layout.row_autostart,
            layout.scale,
            pal,
            fonts,
            "开机自动启动",
            "登录 Windows 后免弹窗静默启动并驻留托盘",
            st.hovered == Some(HitTarget::ToggleAutostart),
            st.pressed == Some(HitTarget::ToggleAutostart),
            Some(st.snapshot.autostart_enabled),
        );
        draw_divider(
            hdc,
            layout.row_autostart.left + sp(18),
            layout.row_autostart.right - sp(18),
            layout.row_autostart.bottom,
            pal.divider,
        );

        let update_sub = if st.snapshot.update_busy {
            "正在连接 GitHub 检查或下载更新，请稍候...".to_string()
        } else {
            format!("当前版本 v{APP_VERSION} · 检查 GitHub 最新版并一键升级")
        };
        draw_panel_row(
            hdc,
            layout.row_check_update,
            layout.scale,
            pal,
            fonts,
            "检查软件更新",
            &update_sub,
            !st.snapshot.update_busy && st.hovered == Some(HitTarget::CheckUpdate),
            !st.snapshot.update_busy && st.pressed == Some(HitTarget::CheckUpdate),
            None,
        );

        SelectClipRgn(hdc, null_mut());
        DeleteObject(panel_clip);
    }
}

unsafe fn draw_hero_section(
    hdc: HDC,
    rc: RECT,
    scale: f32,
    st: &MainWndState,
    pal: &ThemePalette,
    fonts: &DrawFonts,
) {
    let sp = |v: i32| ((v as f32) * scale).round() as i32;
    let radius = sp(14);
    let hovered = st.hovered == Some(HitTarget::HeroAction);
    let pressed = st.pressed == Some(HitTarget::HeroAction);

    unsafe {
        if st.snapshot.kbd_filter_status.is_ready() {
            let (c1, c2) = if pressed {
                (pal.accent_press_left, pal.accent_press_right)
            } else if hovered {
                (pal.accent_hover_left, pal.accent_hover_right)
            } else {
                (pal.accent_left, pal.accent_right)
            };
            draw_rounded_horizontal_gradient(hdc, rc, radius, c1, c2, pal.accent_border);

            SelectObject(hdc, fonts.cta);
            SetTextColor(hdc, rgb(255, 255, 255));
            let mut label_rc = RECT {
                left: rc.left + sp(22),
                top: rc.top,
                right: if st.snapshot.hotkey_registered {
                    rc.right - sp(144)
                } else {
                    rc.right - sp(22)
                },
                bottom: rc.bottom,
            };
            let align = if st.snapshot.hotkey_registered {
                DT_LEFT
            } else {
                DT_CENTER
            };
            let title_w = to_wide("立即进入隐私锁屏");
            DrawTextW(
                hdc,
                title_w.as_ptr(),
                -1,
                &mut label_rc,
                align | DT_VCENTER | DT_SINGLELINE,
            );

            if st.snapshot.hotkey_registered {
                let cap_w = sp(110);
                let cap_h = sp(30);
                let cap_x = rc.right - sp(18) - cap_w;
                let cap_y = (rc.top + rc.bottom - cap_h) / 2;
                draw_rounded_rect(
                    hdc,
                    cap_x,
                    cap_y,
                    cap_x + cap_w,
                    cap_y + cap_h,
                    sp(10),
                    pal.keycap_bg,
                    pal.keycap_bd,
                    1,
                );
                SelectObject(hdc, fonts.badge);
                SetTextColor(hdc, pal.keycap_text);
                let mut cap_rc = RECT {
                    left: cap_x,
                    top: cap_y,
                    right: cap_x + cap_w,
                    bottom: cap_y + cap_h,
                };
                let cap_w_str = to_wide("Ctrl + Alt + L");
                DrawTextW(
                    hdc,
                    cap_w_str.as_ptr(),
                    -1,
                    &mut cap_rc,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
        } else {
            let (card_bg, card_bd, title_txt, desc_txt, btn_txt, btn_c1, btn_c2, btn_bd, btn_text) =
                if st.snapshot.kbd_filter_enabling {
                    (
                        pal.init_card_bg,
                        pal.accent_border,
                        "正在开启系统按键防护...",
                        "后台配置中（约 10~40 秒），完成后提醒重启",
                        "配置中...",
                        pal.accent_press_left,
                        pal.accent_press_right,
                        pal.accent_border,
                        rgb(224, 242, 254),
                    )
                } else if st.snapshot.kbd_filter_status == KeyboardFilterStatus::InstalledStopped {
                    (
                        pal.warn_card_bg,
                        if hovered {
                            rgb(217, 152, 46)
                        } else {
                            pal.warn_bd
                        },
                        "防护已配置 · 重启电脑后即可使用",
                        "重启后打开 VeilLock 自动就绪，无需重复设置",
                        "立即重启",
                        if pressed {
                            (180, 108, 14)
                        } else if hovered {
                            (234, 158, 26)
                        } else {
                            (217, 119, 6)
                        },
                        if pressed {
                            (146, 86, 10)
                        } else if hovered {
                            (217, 134, 16)
                        } else {
                            (180, 83, 9)
                        },
                        rgb(252, 211, 77),
                        rgb(255, 255, 255),
                    )
                } else {
                    (
                        pal.init_card_bg,
                        if hovered {
                            pal.accent_border
                        } else {
                            pal.init_card_bd
                        },
                        "首次使用需开启系统按键防护",
                        "防止锁屏被快捷键退出，完成后提醒重启生效",
                        "一键开启防护",
                        if pressed {
                            pal.accent_press_left
                        } else if hovered {
                            pal.accent_hover_left
                        } else {
                            pal.accent_left
                        },
                        if pressed {
                            pal.accent_press_right
                        } else if hovered {
                            pal.accent_hover_right
                        } else {
                            pal.accent_right
                        },
                        pal.accent_border,
                        rgb(255, 255, 255),
                    )
                };

            draw_rounded_rect(
                hdc,
                rc.left,
                rc.top,
                rc.right,
                rc.bottom,
                radius * 2,
                card_bg,
                card_bd,
                1,
            );

            let btn_w = sp(106);
            let btn_h = sp(36);
            let btn_rc = RECT {
                left: rc.right - sp(16) - btn_w,
                top: (rc.top + rc.bottom - btn_h) / 2,
                right: rc.right - sp(16),
                bottom: (rc.top + rc.bottom + btn_h) / 2,
            };

            SelectObject(hdc, fonts.row_title);
            SetTextColor(hdc, pal.text);
            let mut tr = RECT {
                left: rc.left + sp(18),
                top: rc.top + sp(14),
                right: btn_rc.left - sp(10),
                bottom: rc.top + sp(37),
            };
            let tw = to_wide(title_txt);
            DrawTextW(
                hdc,
                tw.as_ptr(),
                -1,
                &mut tr,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );

            SelectObject(hdc, fonts.sub);
            SetTextColor(hdc, pal.subtext);
            let mut dr = RECT {
                left: rc.left + sp(18),
                top: rc.top + sp(39),
                right: btn_rc.left - sp(10),
                bottom: rc.bottom - sp(12),
            };
            let dw = to_wide(desc_txt);
            DrawTextW(
                hdc,
                dw.as_ptr(),
                -1,
                &mut dr,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );

            draw_rounded_horizontal_gradient(hdc, btn_rc, sp(9), btn_c1, btn_c2, btn_bd);
            SelectObject(hdc, fonts.badge);
            SetTextColor(hdc, btn_text);
            let mut btr = btn_rc;
            let bw = to_wide(btn_txt);
            DrawTextW(
                hdc,
                bw.as_ptr(),
                -1,
                &mut btr,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_panel_row(
    hdc: HDC,
    rc: RECT,
    scale: f32,
    pal: &ThemePalette,
    fonts: &DrawFonts,
    title: &str,
    subtitle: &str,
    hovered: bool,
    pressed: bool,
    toggle_state: Option<bool>,
) {
    unsafe {
        if hovered || pressed {
            let fill = if pressed {
                pal.surface_press
            } else {
                pal.surface_hover
            };
            let b = CreateSolidBrush(fill);
            FillRect(hdc, &rc, b);
            DeleteObject(b);
        }
        draw_action_row_content(
            hdc,
            rc,
            scale,
            pal,
            fonts,
            title,
            subtitle,
            hovered,
            toggle_state,
        );
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_action_row_content(
    hdc: HDC,
    rc: RECT,
    scale: f32,
    pal: &ThemePalette,
    fonts: &DrawFonts,
    title: &str,
    subtitle: &str,
    hovered: bool,
    toggle_state: Option<bool>,
) {
    let sp = |v: i32| ((v as f32) * scale).round() as i32;
    let mid_y = (rc.top + rc.bottom) / 2;
    unsafe {
        SelectObject(hdc, fonts.row_title);
        SetTextColor(hdc, pal.text);
        let mut tr = RECT {
            left: rc.left + sp(18),
            top: mid_y - sp(20),
            right: rc.right - sp(76),
            bottom: mid_y + sp(1),
        };
        let tw = to_wide(title);
        DrawTextW(
            hdc,
            tw.as_ptr(),
            -1,
            &mut tr,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        SelectObject(hdc, fonts.sub);
        SetTextColor(hdc, pal.subtext);
        let mut sr = RECT {
            left: rc.left + sp(18),
            top: mid_y + sp(2),
            right: rc.right - sp(76),
            bottom: mid_y + sp(22),
        };
        let sw = to_wide(subtitle);
        DrawTextW(
            hdc,
            sw.as_ptr(),
            -1,
            &mut sr,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        if let Some(on) = toggle_state {
            let tw_px = sp(44);
            let th_px = sp(24);
            let tx = rc.right - sp(18) - tw_px;
            let ty = mid_y - th_px / 2;
            let (track_bg, track_bd) = if on {
                (pal.toggle_on_bg, pal.toggle_on_bd)
            } else {
                (pal.toggle_off_bg, pal.toggle_off_bd)
            };
            draw_rounded_rect(
                hdc,
                tx,
                ty,
                tx + tw_px,
                ty + th_px,
                th_px,
                track_bg,
                track_bd,
                1,
            );

            let knob_d = th_px - sp(6);
            let kx = if on {
                tx + tw_px - knob_d - sp(3)
            } else {
                tx + sp(3)
            };
            let ky = ty + sp(3);
            let kb = CreateSolidBrush(pal.toggle_knob);
            let kp = CreatePen(PS_SOLID, 1, pal.toggle_knob);
            let ob = SelectObject(hdc, kb);
            let op = SelectObject(hdc, kp);
            Ellipse(hdc, kx, ky, kx + knob_d, ky + knob_d);
            SelectObject(hdc, ob);
            SelectObject(hdc, op);
            DeleteObject(kb);
            DeleteObject(kp);
        } else {
            SelectObject(hdc, fonts.row_title);
            SetTextColor(
                hdc,
                if hovered {
                    pal.accent_border
                } else {
                    pal.muted
                },
            );
            let mut ar = RECT {
                left: rc.right - sp(34),
                top: rc.top,
                right: rc.right - sp(14),
                bottom: rc.bottom,
            };
            let aw = to_wide("›");
            DrawTextW(
                hdc,
                aw.as_ptr(),
                -1,
                &mut ar,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        }
    }
}

unsafe fn draw_divider(hdc: HDC, x1: i32, x2: i32, y: i32, color: COLORREF) {
    unsafe {
        let pen = CreatePen(PS_SOLID, 1, color);
        let op = SelectObject(hdc, pen);
        MoveToEx(hdc, x1, y, null_mut());
        LineTo(hdc, x2, y);
        SelectObject(hdc, op);
        DeleteObject(pen);
    }
}

unsafe fn draw_circle(hdc: HDC, cx: i32, cy: i32, r: i32, color: COLORREF) {
    unsafe {
        draw_circle_with_border(hdc, cx, cy, r, color, color);
    }
}

unsafe fn draw_circle_with_border(
    hdc: HDC,
    cx: i32,
    cy: i32,
    r: i32,
    fill: COLORREF,
    border: COLORREF,
) {
    unsafe {
        let b = CreateSolidBrush(fill);
        let p = CreatePen(PS_SOLID, 1, border);
        let ob = SelectObject(hdc, b);
        let op = SelectObject(hdc, p);
        Ellipse(hdc, cx - r, cy - r, cx + r, cy + r);
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
        DeleteObject(b);
        DeleteObject(p);
    }
}

unsafe fn draw_vertical_gradient(hdc: HDC, rc: RECT, top_rgb: (u8, u8, u8), bot_rgb: (u8, u8, u8)) {
    let h = (rc.bottom - rc.top).max(1);
    let step = 2;
    let mut y = rc.top;
    while y < rc.bottom {
        let t = ((y - rc.top) as f32 / h as f32).clamp(0.0, 1.0);
        let r = lerp_u8(top_rgb.0, bot_rgb.0, t);
        let g = lerp_u8(top_rgb.1, bot_rgb.1, t);
        let b = lerp_u8(top_rgb.2, bot_rgb.2, t);
        unsafe {
            let brush = CreateSolidBrush(rgb(r, g, b));
            let band = RECT {
                left: rc.left,
                top: y,
                right: rc.right,
                bottom: (y + step).min(rc.bottom),
            };
            FillRect(hdc, &band, brush);
            DeleteObject(brush);
        }
        y += step;
    }
}

unsafe fn draw_rounded_horizontal_gradient(
    hdc: HDC,
    rc: RECT,
    radius: i32,
    left_rgb: (u8, u8, u8),
    right_rgb: (u8, u8, u8),
    border: COLORREF,
) {
    unsafe {
        let rgn = CreateRoundRectRgn(
            rc.left,
            rc.top,
            rc.right + 1,
            rc.bottom + 1,
            radius * 2,
            radius * 2,
        );
        SelectClipRgn(hdc, rgn);

        let w = (rc.right - rc.left).max(1);
        let step = 2;
        let mut x = rc.left;
        while x < rc.right {
            let t = ((x - rc.left) as f32 / w as f32).clamp(0.0, 1.0);
            let r = lerp_u8(left_rgb.0, right_rgb.0, t);
            let g = lerp_u8(left_rgb.1, right_rgb.1, t);
            let b = lerp_u8(left_rgb.2, right_rgb.2, t);
            let brush = CreateSolidBrush(rgb(r, g, b));
            let col = RECT {
                left: x,
                top: rc.top,
                right: (x + step).min(rc.right),
                bottom: rc.bottom,
            };
            FillRect(hdc, &col, brush);
            DeleteObject(brush);
            x += step;
        }

        SelectClipRgn(hdc, null_mut());
        DeleteObject(rgn);
        draw_rounded_border(hdc, rc, radius * 2, border, 1);
    }
}

unsafe fn draw_rounded_border(
    hdc: HDC,
    rc: RECT,
    ellipse_diameter: i32,
    border: COLORREF,
    border_width: i32,
) {
    unsafe {
        let p = CreatePen(PS_SOLID, border_width, border);
        let ob = SelectObject(hdc, GetStockObject(NULL_BRUSH));
        let op = SelectObject(hdc, p);
        RoundRect(
            hdc,
            rc.left,
            rc.top,
            rc.right,
            rc.bottom,
            ellipse_diameter,
            ellipse_diameter,
        );
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
        DeleteObject(p);
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_rounded_rect(
    hdc: HDC,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    radius: i32,
    fill: COLORREF,
    border: COLORREF,
    border_width: i32,
) {
    unsafe {
        let b = CreateSolidBrush(fill);
        let p = CreatePen(PS_SOLID, border_width, border);
        let ob = SelectObject(hdc, b);
        let op = SelectObject(hdc, p);
        RoundRect(hdc, left, top, right, bottom, radius, radius);
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
        DeleteObject(b);
        DeleteObject(p);
    }
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    ((a as f32) + (b as f32 - a as f32) * t)
        .round()
        .clamp(0.0, 255.0) as u8
}

unsafe fn create_font(height: i32, weight: i32) -> HFONT {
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

fn ensure_main_class_registered() -> Result<(), String> {
    MAIN_WND_CLASS_REGISTERED
        .get_or_init(|| {
            let hinst = unsafe { GetModuleHandleW(null()) };
            let cls = to_wide(MAIN_WND_CLASS);
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(main_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: load_app_icon(48, 48),
                hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: cls.as_ptr(),
                hIconSm: load_app_icon(16, 16),
            };
            if unsafe { RegisterClassExW(&wc) } == 0 {
                Err("注册主控窗口类失败".to_string())
            } else {
                Ok(())
            }
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn center(rc: RECT) -> (i32, i32) {
        ((rc.left + rc.right) / 2, (rc.top + rc.bottom) / 2)
    }

    #[test]
    fn sidebar_layout_is_aligned_and_covers_all_tabs_controls() {
        let layout = compute_main_layout(LOGICAL_W, LOGICAL_H);

        // 校验左右分区边界及 2+3 锁屏外观严格齐平
        assert!(layout.content_left > layout.sidebar_right);
        assert_eq!(layout.bg_cards[0].left, layout.bg_cards[2].left);
        assert_eq!(layout.bg_cards[1].right, layout.bg_cards[4].right);
        assert_eq!(layout.bg_cards[0].left, layout.hero_card.left);
        assert_eq!(layout.bg_cards[1].right, layout.hero_card.right);
        assert_eq!(layout.theme_cards[0].left, layout.theme_cards[2].left);
        assert_eq!(layout.theme_cards[1].right, layout.theme_cards[3].right);
        assert_eq!(layout.settings_panel.left, layout.hero_card.left);
        assert_eq!(layout.settings_panel.right, layout.hero_card.right);
        assert!(layout.settings_panel.bottom < layout.footer_rect.top);
        assert!(layout.exit_btn.bottom < LOGICAL_H);

        // 侧边栏导航与退出按钮在任意标签页均可命中
        for (i, &tab) in SidebarTab::ALL.iter().enumerate() {
            let (x, y) = center(layout.nav_items[i]);
            assert_eq!(
                hit_test(&layout, SidebarTab::Overview, x, y),
                Some(HitTarget::Nav(tab))
            );
        }
        let (ex, ey) = center(layout.exit_btn);
        assert_eq!(
            hit_test(&layout, SidebarTab::Settings, ex, ey),
            Some(HitTarget::ExitApp)
        );

        // Tab 0: 锁屏总览
        let (hx, hy) = center(layout.hero_card);
        assert_eq!(
            hit_test(&layout, SidebarTab::Overview, hx, hy),
            Some(HitTarget::HeroAction)
        );
        for (i, &rc) in layout.bg_cards.iter().enumerate() {
            let (x, y) = center(rc);
            assert_eq!(
                hit_test(&layout, SidebarTab::Overview, x, y),
                Some(HitTarget::Background(i))
            );
        }

        // Tab 1: 界面主题
        for (i, &rc) in layout.theme_cards.iter().enumerate() {
            let (x, y) = center(rc);
            assert_eq!(
                hit_test(&layout, SidebarTab::Appearance, x, y),
                Some(HitTarget::ThemeCard(i))
            );
        }
        let (fx, fy) = center(layout.follow_sys_card);
        assert_eq!(
            hit_test(&layout, SidebarTab::Appearance, fx, fy),
            Some(HitTarget::ToggleFollowSystemTheme)
        );

        // Tab 2: 安全设置
        let (px, py) = center(layout.row_change_pwd);
        assert_eq!(
            hit_test(&layout, SidebarTab::Settings, px, py),
            Some(HitTarget::ChangePassword)
        );
        let (sx, sy) = center(layout.row_self_test);
        assert_eq!(
            hit_test(&layout, SidebarTab::Settings, sx, sy),
            Some(HitTarget::SelfTest)
        );
        let (kx, ky) = center(layout.row_keep_awake);
        assert_eq!(
            hit_test(&layout, SidebarTab::Settings, kx, ky),
            Some(HitTarget::ToggleKeepAwake)
        );
        let (ax, ay) = center(layout.row_autostart);
        assert_eq!(
            hit_test(&layout, SidebarTab::Settings, ax, ay),
            Some(HitTarget::ToggleAutostart)
        );
        let (ux, uy) = center(layout.row_check_update);
        assert_eq!(
            hit_test(&layout, SidebarTab::Settings, ux, uy),
            Some(HitTarget::CheckUpdate)
        );
    }
}
