//! VeilLock 自绘主题化模态弹窗（替代 Windows 默认白底 MessageBox）。
//! - 自动同步当前生效的 4 套主题（曜石暗夜 / 霜雪明净 / 翠微石墨 / 琥珀暖岩）与 Win11 深/浅圆角标题栏；
//! - 适用于运行环境自检报告、防护开启确认、重启提醒与错误提示；
//! - 根据正文内容通过 `DT_CALCRECT` 动态计算高度，避免长文本截断或多余留白。

use std::cell::RefCell;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreatePen, CreateRoundRectRgn, CreateSolidBrush,
    DEFAULT_CHARSET, DEFAULT_PITCH, DT_CALCRECT, DT_CENTER, DT_LEFT, DT_SINGLELINE, DT_VCENTER,
    DT_WORDBREAK, DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint, FW_NORMAL, FW_SEMIBOLD,
    FillRect, GetDC, GetStockObject, HDC, HFONT, InvalidateRect, NULL_BRUSH, OUT_DEFAULT_PRECIS,
    PAINTSTRUCT, PS_SOLID, ReleaseDC, RoundRect, SRCCOPY, SelectClipRgn, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetClientRect, GetMessageW, GetSystemMetrics, IDC_ARROW, IDC_HAND, IsWindowVisible,
    LoadCursorW, MSG, PostQuitMessage, PostThreadMessageW, RegisterClassExW, SM_CXSCREEN,
    SM_CYSCREEN, SW_SHOWNORMAL, SetCursor, SetForegroundWindow, SetWindowPos, ShowWindow,
    TranslateMessage, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_NULL, WM_PAINT, WM_SETCURSOR, WNDCLASSEXW, WS_CAPTION,
    WS_EX_TOPMOST, WS_OVERLAPPED, WS_SYSMENU,
};

use crate::theme::{ThemePalette, active_ui_theme, rgb};
use crate::unlock_state::VK_ESCAPE;
use crate::win_util::{apply_window_chrome, load_app_icon, to_wide};

const NOTICE_WND_CLASS: &str = "VeilLock_NoticeDialogClass";
const VK_RETURN: u32 = 0x0D;
const LOGICAL_W: i32 = 456;

static NOTICE_CLASS_REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    Info,
    Error,
    Confirm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoticeHit {
    Primary,
    Secondary,
}

#[derive(Clone, Copy)]
struct NoticeLayout {
    scale: f32,
    icon_cx: i32,
    icon_cy: i32,
    icon_r: i32,
    title_rect: RECT,
    body_card: RECT,
    body_text: RECT,
    primary_btn: RECT,
    secondary_btn: Option<RECT>,
}

struct NoticeState {
    kind: NoticeKind,
    palette: ThemePalette,
    title: String,
    body: String,
    primary_label: String,
    secondary_label: Option<String>,
    hovered: Option<NoticeHit>,
    pressed: Option<NoticeHit>,
    tracking_mouse: bool,
    confirmed: bool,
    finished: bool,
}

thread_local! {
    static ACTIVE_NOTICE: RefCell<Option<NoticeState>> = const { RefCell::new(None) };
}

/// 弹出自绘现代主题模态弹窗；若 `secondary_label` 为 `Some` 则展示双按钮，返回用户是否点击主按钮。
pub fn show_notice_dialog(
    parent: HWND,
    kind: NoticeKind,
    title: &str,
    body: &str,
    primary_label: &str,
    secondary_label: Option<&str>,
    topmost: bool,
) -> Result<bool, String> {
    ensure_notice_class_registered()?;
    let palette = ThemePalette::for_theme(active_ui_theme());

    let hinst = unsafe { GetModuleHandleW(null()) };
    let cls = to_wide(NOTICE_WND_CLASS);
    let win_title = to_wide(&format!("VeilLock - {title}"));
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU;
    let ex_style = if topmost { WS_EX_TOPMOST } else { 0 };

    let visible_owner = if !parent.is_null() && unsafe { IsWindowVisible(parent) } != 0 {
        parent
    } else {
        null_mut()
    };

    // 先以默认高度创建再按真实 DPI 与文本折行高度精确调整
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            cls.as_ptr(),
            win_title.as_ptr(),
            style,
            0,
            0,
            LOGICAL_W,
            260,
            visible_owner,
            null_mut(),
            hinst,
            null(),
        )
    };
    if hwnd.is_null() {
        return Err("创建自绘提示窗口失败".to_string());
    }

    apply_window_chrome(hwnd, !palette.is_light);

    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let scale = dpi as f32 / 96.0;
    let client_w = (LOGICAL_W as f32 * scale).round() as i32;
    let body_h = measure_body_height(client_w, scale, body);
    let client_h = compute_client_height(scale, body_h);

    let mut rc = RECT {
        left: 0,
        top: 0,
        right: client_w,
        bottom: client_h,
    };
    unsafe {
        let _ = AdjustWindowRectExForDpi(&mut rc, style, 0, ex_style, dpi);
        let win_w = rc.right - rc.left;
        let win_h = rc.bottom - rc.top;
        let sx = GetSystemMetrics(SM_CXSCREEN);
        let sy = GetSystemMetrics(SM_CYSCREEN);
        let x = ((sx - win_w) / 2).max(20);
        let y = ((sy - win_h) / 2).max(20);
        SetWindowPos(hwnd, null_mut(), x, y, win_w, win_h, 0);
    }

    ACTIVE_NOTICE.with(|slot| {
        *slot.borrow_mut() = Some(NoticeState {
            kind,
            palette,
            title: title.to_string(),
            body: body.to_string(),
            primary_label: primary_label.to_string(),
            secondary_label: secondary_label.map(|s| s.to_string()),
            hovered: None,
            pressed: None,
            tracking_mouse: false,
            confirmed: false,
            finished: false,
        });
    });

    let parent_disabled = !visible_owner.is_null();
    if parent_disabled {
        unsafe {
            let _ = EnableWindow(visible_owner, 0);
        }
    }

    unsafe {
        ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(hwnd);

        let mut msg: MSG = std::mem::zeroed();
        while !is_notice_finished() {
            let ret = GetMessageW(&mut msg, null_mut(), 0, 0);
            if ret == 0 {
                PostQuitMessage(msg.wParam as i32);
                break;
            }
            if ret < 0 {
                break;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if parent_disabled {
        unsafe {
            let _ = EnableWindow(visible_owner, 1);
            let _ = SetForegroundWindow(visible_owner);
        }
    }

    let confirmed = ACTIVE_NOTICE.with(|slot| {
        slot.borrow_mut()
            .take()
            .map(|st| st.confirmed)
            .unwrap_or(false)
    });
    Ok(confirmed)
}

fn is_notice_finished() -> bool {
    ACTIVE_NOTICE.with(|slot| slot.borrow().as_ref().map(|s| s.finished).unwrap_or(true))
}

fn measure_body_height(client_w: i32, scale: f32, body: &str) -> i32 {
    let sp = |v: i32| ((v as f32) * scale).round() as i32;
    let text_w = (client_w - sp(24) * 2 - sp(16) * 2).max(sp(220));
    unsafe {
        let hdc = GetDC(null_mut());
        let font = create_font(sp(13).max(11), FW_NORMAL as i32);
        let old = SelectObject(hdc, font);
        let mut calc = RECT {
            left: 0,
            top: 0,
            right: text_w,
            bottom: 0,
        };
        let wide = to_wide(body);
        DrawTextW(
            hdc,
            wide.as_ptr(),
            -1,
            &mut calc,
            DT_CALCRECT | DT_WORDBREAK,
        );
        SelectObject(hdc, old);
        DeleteObject(font);
        ReleaseDC(null_mut(), hdc);
        calc.bottom.clamp(sp(42), sp(360))
    }
}

fn compute_client_height(scale: f32, measured_body_h: i32) -> i32 {
    let sp = |v: i32| ((v as f32) * scale).round() as i32;
    // 顶部标题区(64) + 正文卡内边距(28) + 正文高 + 底部按钮区(68)
    (sp(64) + sp(28) + measured_body_h + sp(68)).clamp(sp(206), sp(560))
}

fn compute_notice_layout(w: i32, h: i32, has_secondary: bool) -> NoticeLayout {
    let scale = (w as f32 / LOGICAL_W as f32).clamp(0.85, 3.0);
    let sp = |v: i32| ((v as f32) * scale).round() as i32;
    let pad = sp(24);

    let icon_r = sp(14).max(12);
    let icon_cx = pad + icon_r;
    let icon_cy = sp(34);

    let title_rect = RECT {
        left: pad + icon_r * 2 + sp(12),
        top: sp(18),
        right: w - pad,
        bottom: sp(50),
    };

    let btn_h = sp(36);
    let btn_bottom = h - sp(18);
    let btn_top = btn_bottom - btn_h;
    let primary_w = sp(108);
    let secondary_w = sp(96);
    let btn_gap = sp(10);

    let primary_btn = RECT {
        left: w - pad - primary_w,
        top: btn_top,
        right: w - pad,
        bottom: btn_bottom,
    };
    let secondary_btn = if has_secondary {
        Some(RECT {
            left: primary_btn.left - btn_gap - secondary_w,
            top: btn_top,
            right: primary_btn.left - btn_gap,
            bottom: btn_bottom,
        })
    } else {
        None
    };

    let body_card = RECT {
        left: pad,
        top: sp(62),
        right: w - pad,
        bottom: btn_top - sp(16),
    };
    let body_text = RECT {
        left: body_card.left + sp(16),
        top: body_card.top + sp(14),
        right: body_card.right - sp(16),
        bottom: body_card.bottom - sp(14),
    };

    NoticeLayout {
        scale,
        icon_cx,
        icon_cy,
        icon_r,
        title_rect,
        body_card,
        body_text,
        primary_btn,
        secondary_btn,
    }
}

fn pt_in_rect(rc: RECT, x: i32, y: i32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

fn hit_test(layout: &NoticeLayout, x: i32, y: i32) -> Option<NoticeHit> {
    if pt_in_rect(layout.primary_btn, x, y) {
        return Some(NoticeHit::Primary);
    }
    if let Some(sec) = layout.secondary_btn
        && pt_in_rect(sec, x, y)
    {
        return Some(NoticeHit::Secondary);
    }
    None
}

fn unpack_xy(l_param: LPARAM) -> (i32, i32) {
    let x = (l_param as i32) as i16 as i32;
    let y = ((l_param as i32) >> 16) as i16 as i32;
    (x, y)
}

fn current_notice_layout(hwnd: HWND) -> NoticeLayout {
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: LOGICAL_W,
        bottom: 240,
    };
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let has_sec = ACTIVE_NOTICE.with(|s| {
        s.borrow()
            .as_ref()
            .is_some_and(|st| st.secondary_label.is_some())
    });
    compute_notice_layout(
        (rc.right - rc.left).max(280),
        (rc.bottom - rc.top).max(160),
        has_sec,
    )
}

unsafe extern "system" fn notice_wnd_proc(
    hwnd: HWND,
    msg: u32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_KEYDOWN => {
            let vk = w_param as u32;
            if vk == VK_RETURN {
                ACTIVE_NOTICE.with(|s| {
                    if let Some(st) = s.borrow_mut().as_mut() {
                        st.confirmed = true;
                    }
                });
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return 0;
            }
            if vk == VK_ESCAPE {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
        }
        WM_SETCURSOR => {
            let hovering =
                ACTIVE_NOTICE.with(|s| s.borrow().as_ref().is_some_and(|st| st.hovered.is_some()));
            if (l_param & 0xFFFF) == 1 && hovering {
                unsafe {
                    SetCursor(LoadCursorW(null_mut(), IDC_HAND));
                }
                return 1;
            }
            unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
        }
        WM_MOUSEMOVE => {
            let (x, y) = unpack_xy(l_param);
            let layout = current_notice_layout(hwnd);
            let next = hit_test(&layout, x, y);
            let redraw = ACTIVE_NOTICE.with(|slot| {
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
                    if st.hovered != next {
                        st.hovered = next;
                        return true;
                    }
                }
                false
            });
            if redraw {
                unsafe {
                    let _ = InvalidateRect(hwnd, null(), 0);
                }
            }
            0
        }
        WM_MOUSELEAVE => {
            let redraw = ACTIVE_NOTICE.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    st.tracking_mouse = false;
                    let had = st.hovered.is_some() || st.pressed.is_some();
                    st.hovered = None;
                    st.pressed = None;
                    return had;
                }
                false
            });
            if redraw {
                unsafe {
                    let _ = InvalidateRect(hwnd, null(), 0);
                }
            }
            0
        }
        WM_LBUTTONDOWN => {
            let (x, y) = unpack_xy(l_param);
            let layout = current_notice_layout(hwnd);
            let hit = hit_test(&layout, x, y);
            let redraw = ACTIVE_NOTICE.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut()
                    && st.pressed != hit
                {
                    st.pressed = hit;
                    return true;
                }
                false
            });
            if redraw {
                unsafe {
                    let _ = InvalidateRect(hwnd, null(), 0);
                }
            }
            0
        }
        WM_LBUTTONUP => {
            let (x, y) = unpack_xy(l_param);
            let layout = current_notice_layout(hwnd);
            let released = hit_test(&layout, x, y);
            let decided = ACTIVE_NOTICE.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    let pressed = st.pressed.take();
                    if let Some(target) = pressed
                        && released == Some(target)
                    {
                        st.confirmed = target == NoticeHit::Primary;
                        return true;
                    }
                }
                false
            });
            if decided {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            } else {
                unsafe {
                    let _ = InvalidateRect(hwnd, null(), 0);
                }
            }
            0
        }
        WM_PAINT => {
            paint_notice_window(hwnd);
            0
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            ACTIVE_NOTICE.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    st.finished = true;
                }
            });
            unsafe {
                let _ = PostThreadMessageW(GetCurrentThreadId(), WM_NULL, 0, 0);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) },
    }
}

fn paint_notice_window(hwnd: HWND) {
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: LOGICAL_W,
        bottom: 240,
    };
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let w = (rc.right - rc.left).max(280);
    let h = (rc.bottom - rc.top).max(160);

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
            ACTIVE_NOTICE.with(|slot| {
                if let Some(st) = slot.borrow().as_ref() {
                    let layout = compute_notice_layout(w, h, st.secondary_label.is_some());
                    draw_notice_surface(mem_dc, w, h, &layout, st);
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

unsafe fn draw_notice_surface(hdc: HDC, w: i32, h: i32, layout: &NoticeLayout, st: &NoticeState) {
    let sp = |v: i32| ((v as f32) * layout.scale).round() as i32;
    let pal = st.palette;

    unsafe {
        let bg = CreateSolidBrush(pal.win_bg);
        let full = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        FillRect(hdc, &full, bg);
        DeleteObject(bg);
        SetBkMode(hdc, TRANSPARENT as i32);

        let title_font = create_font(sp(16).max(13), FW_SEMIBOLD as i32);
        let body_font = create_font(sp(13).max(11), FW_NORMAL as i32);
        let btn_font = create_font(sp(13).max(11), FW_SEMIBOLD as i32);
        let icon_font = create_font(sp(14).max(12), FW_SEMIBOLD as i32);
        let old_f = SelectObject(hdc, icon_font);

        // 顶部语义圆标（信息 / 确认 / 错误）
        let (ib_bg, ib_bd, ib_txt, glyph) = match st.kind {
            NoticeKind::Info => (pal.ok_bg, pal.ok_bd, pal.ok_text, "i"),
            NoticeKind::Confirm => (
                pal.accent_soft_bg,
                pal.accent_border,
                pal.accent_soft_text,
                "?",
            ),
            NoticeKind::Error => (
                pal.exit_hover_bg,
                pal.exit_hover_bd,
                pal.exit_hover_text,
                "!",
            ),
        };
        let b = CreateSolidBrush(ib_bg);
        let p = CreatePen(PS_SOLID, 1, ib_bd);
        let ob = SelectObject(hdc, b);
        let op = SelectObject(hdc, p);
        Ellipse(
            hdc,
            layout.icon_cx - layout.icon_r,
            layout.icon_cy - layout.icon_r,
            layout.icon_cx + layout.icon_r,
            layout.icon_cy + layout.icon_r,
        );
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
        DeleteObject(b);
        DeleteObject(p);

        SetTextColor(hdc, ib_txt);
        let mut irc = RECT {
            left: layout.icon_cx - layout.icon_r,
            top: layout.icon_cy - layout.icon_r,
            right: layout.icon_cx + layout.icon_r,
            bottom: layout.icon_cy + layout.icon_r,
        };
        let gw = to_wide(glyph);
        DrawTextW(
            hdc,
            gw.as_ptr(),
            -1,
            &mut irc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        // 标题
        SelectObject(hdc, title_font);
        SetTextColor(hdc, pal.text);
        let mut trc = layout.title_rect;
        let tw = to_wide(&st.title);
        DrawTextW(
            hdc,
            tw.as_ptr(),
            -1,
            &mut trc,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );

        // 正文柔和卡片
        draw_rounded_rect(
            hdc,
            layout.body_card,
            sp(12) * 2,
            pal.surface,
            pal.border,
            1,
        );
        SelectObject(hdc, body_font);
        SetTextColor(hdc, pal.subtext);
        let mut brc = layout.body_text;
        let bw = to_wide(&st.body);
        DrawTextW(hdc, bw.as_ptr(), -1, &mut brc, DT_LEFT | DT_WORDBREAK);

        // 次按钮（取消 / 稍后再说）
        SelectObject(hdc, btn_font);
        if let (Some(sec_rc), Some(sec_label)) =
            (layout.secondary_btn, st.secondary_label.as_deref())
        {
            let sec_hover = st.hovered == Some(NoticeHit::Secondary);
            let sec_press = st.pressed == Some(NoticeHit::Secondary);
            let (sb, spd) = if sec_press {
                (pal.surface_press, pal.border_hover)
            } else if sec_hover {
                (pal.secondary_btn_hover_bg, pal.border_hover)
            } else {
                (pal.secondary_btn_bg, pal.secondary_btn_bd)
            };
            draw_rounded_rect(hdc, sec_rc, sp(9) * 2, sb, spd, 1);
            SetTextColor(hdc, pal.secondary_btn_text);
            let mut s_tr = sec_rc;
            let sw = to_wide(sec_label);
            DrawTextW(
                hdc,
                sw.as_ptr(),
                -1,
                &mut s_tr,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        }

        // 主按钮（主题渐变强调色）
        let pri_hover = st.hovered == Some(NoticeHit::Primary);
        let pri_press = st.pressed == Some(NoticeHit::Primary);
        let (c1, c2, pbd) = if st.kind == NoticeKind::Error {
            if pri_press {
                ((153, 27, 27), (185, 28, 28), rgb(248, 113, 113))
            } else if pri_hover {
                ((220, 38, 38), (239, 68, 68), rgb(252, 165, 165))
            } else {
                ((185, 28, 28), (220, 38, 38), rgb(248, 113, 113))
            }
        } else if pri_press {
            (
                pal.accent_press_left,
                pal.accent_press_right,
                pal.accent_border,
            )
        } else if pri_hover {
            (
                pal.accent_hover_left,
                pal.accent_hover_right,
                pal.accent_border,
            )
        } else {
            (pal.accent_left, pal.accent_right, pal.accent_border)
        };
        draw_gradient_button(hdc, layout.primary_btn, sp(9), c1, c2, pbd);
        SetTextColor(hdc, rgb(255, 255, 255));
        let mut p_tr = layout.primary_btn;
        let pw = to_wide(&st.primary_label);
        DrawTextW(
            hdc,
            pw.as_ptr(),
            -1,
            &mut p_tr,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        SelectObject(hdc, old_f);
        DeleteObject(title_font);
        DeleteObject(body_font);
        DeleteObject(btn_font);
        DeleteObject(icon_font);
    }
}

unsafe fn draw_rounded_rect(
    hdc: HDC,
    rc: RECT,
    diameter: i32,
    fill: COLORREF,
    border: COLORREF,
    border_width: i32,
) {
    unsafe {
        let b = CreateSolidBrush(fill);
        let p = CreatePen(PS_SOLID, border_width, border);
        let ob = SelectObject(hdc, b);
        let op = SelectObject(hdc, p);
        RoundRect(
            hdc, rc.left, rc.top, rc.right, rc.bottom, diameter, diameter,
        );
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
        DeleteObject(b);
        DeleteObject(p);
    }
}

unsafe fn draw_gradient_button(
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
                right: (x + 2).min(rc.right),
                bottom: rc.bottom,
            };
            FillRect(hdc, &col, brush);
            DeleteObject(brush);
            x += 2;
        }
        SelectClipRgn(hdc, null_mut());
        DeleteObject(rgn);

        let p = CreatePen(PS_SOLID, 1, border);
        let ob = SelectObject(hdc, GetStockObject(NULL_BRUSH));
        let op = SelectObject(hdc, p);
        RoundRect(
            hdc,
            rc.left,
            rc.top,
            rc.right,
            rc.bottom,
            radius * 2,
            radius * 2,
        );
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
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

fn ensure_notice_class_registered() -> Result<(), String> {
    NOTICE_CLASS_REGISTERED
        .get_or_init(|| {
            let hinst = unsafe { GetModuleHandleW(null()) };
            let cls = to_wide(NOTICE_WND_CLASS);
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(notice_wnd_proc),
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
                Err("注册自绘弹窗窗口类失败".to_string())
            } else {
                Ok(())
            }
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notice_layout_positions_buttons_and_body_without_overlap() {
        let layout = compute_notice_layout(LOGICAL_W, 280, true);
        let sec = layout.secondary_btn.expect("secondary button should exist");
        assert!(layout.body_card.bottom < layout.primary_btn.top);
        assert!(sec.right < layout.primary_btn.left);
        assert_eq!(
            hit_test(
                &layout,
                (layout.primary_btn.left + layout.primary_btn.right) / 2,
                (layout.primary_btn.top + layout.primary_btn.bottom) / 2
            ),
            Some(NoticeHit::Primary)
        );
        assert_eq!(
            hit_test(
                &layout,
                (sec.left + sec.right) / 2,
                (sec.top + sec.bottom) / 2
            ),
            Some(NoticeHit::Secondary)
        );
    }
}
