//! 现代深色 Win32 密码设置/修改模态对话框：
//! - Win11 深色标题栏 + 圆角边框 + 自定义品牌 Logo；
//! - 彻底替换传统 Win95 灰底立体控件：深色卡片底 + 无凹陷圆角焦点输入框 + 现代扁平圆角按钮；
//! - 嵌套消息循环绝不调用 PostQuitMessage，关闭前清空编辑框并擦除明文内存。

use std::cell::RefCell;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush,
    DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_LEFT, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK,
    DeleteObject, DrawTextW, EndPaint, FW_MEDIUM, FW_NORMAL, FW_SEMIBOLD, FillRect, HBRUSH, HDC,
    HFONT, InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SelectObject, SetBkColor, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Controls::{DRAWITEMSTRUCT, EM_SETLIMITTEXT, ODS_FOCUS, ODS_SELECTED};
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BS_OWNERDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EN_KILLFOCUS,
    EN_SETFOCUS, ES_AUTOHSCROLL, ES_PASSWORD, GetClientRect, GetMessageW, GetSystemMetrics,
    GetWindowTextLengthW, GetWindowTextW, IDC_ARROW, IDCANCEL, IDOK, IsDialogMessageW, LoadCursorW,
    MSG, PostQuitMessage, PostThreadMessageW, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN,
    SW_SHOWNORMAL, SendMessageW, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage,
    WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT, WM_DESTROY, WM_DRAWITEM, WM_ERASEBKGND, WM_NULL,
    WM_PAINT, WM_SETFONT, WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_EX_TOPMOST, WS_OVERLAPPED,
    WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};

use crate::aa_draw::AaSurface;
use crate::config::{AppConfig, AppTheme};
use crate::crypto::{MAX_PASSWORD_LEN, validate_password_format, zeroize_bytes};
use crate::theme::ThemePalette;
use crate::win_util::{apply_window_chrome, load_app_icon, show_error_box, to_wide};

const DLG_CLASS_NAME: &str = "VeilLock_PasswordDialogClass";
const ID_OLD_EDIT: isize = 2001;
const ID_NEW_EDIT: isize = 2002;
const ID_CONFIRM_EDIT: isize = 2003;

static DLG_CLASS_REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

#[derive(Clone, Copy)]
enum DialogMode {
    InitialSetup,
    ChangePassword,
}

#[derive(Clone, Copy)]
struct DialogCtx {
    parent: HWND,
    hinstance: HINSTANCE,
    font: HFONT,
    dpi_scale: f32,
}

impl DialogCtx {
    fn px(&self, logical: i32) -> i32 {
        (logical as f32 * self.dpi_scale).round() as i32
    }
}

#[derive(Clone, Copy)]
struct FieldFrame {
    id: isize,
    label: &'static str,
    label_rect: RECT,
    box_rect: RECT,
}

struct DialogState {
    mode: DialogMode,
    existing_config: Option<AppConfig>,
    palette: ThemePalette,
    old_edit: HWND,
    new_edit: HWND,
    confirm_edit: HWND,
    focused_id: isize,
    fields: Vec<FieldFrame>,
    hint_rect: RECT,
    font: HFONT,
    label_font: HFONT,
    hint_font: HFONT,
    btn_font: HFONT,
    edit_bg_brush: HBRUSH,
    dpi_scale: f32,
    result_password: Option<String>,
    finished: bool,
}

thread_local! {
    static ACTIVE_DLG: RefCell<Option<DialogState>> = const { RefCell::new(None) };
}

fn ensure_dialog_class_registered() -> Result<(), String> {
    DLG_CLASS_REGISTERED
        .get_or_init(|| {
            let class_name = to_wide(DLG_CLASS_NAME);
            let hinstance = unsafe { GetModuleHandleW(null()) };
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(dialog_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: load_app_icon(48, 48),
                hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: load_app_icon(16, 16),
            };
            if unsafe { RegisterClassExW(&wc) } == 0 {
                return Err("注册密码设置对话框窗口类失败".to_string());
            }
            Ok(())
        })
        .clone()
}

/// 首次运行弹出设置解锁密码对话框。用户取消则返回 Ok(None)。
pub fn prompt_initial_password(theme: AppTheme) -> Result<Option<String>, String> {
    run_password_dialog(DialogMode::InitialSetup, None, theme)
}

/// 修改解锁密码对话框（需先验证当前密码）。用户取消则返回 Ok(None)。
pub fn prompt_change_password(
    existing: &AppConfig,
    theme: AppTheme,
) -> Result<Option<String>, String> {
    run_password_dialog(DialogMode::ChangePassword, Some(existing.clone()), theme)
}

fn run_password_dialog(
    mode: DialogMode,
    existing_config: Option<AppConfig>,
    theme: AppTheme,
) -> Result<Option<String>, String> {
    ensure_dialog_class_registered()?;
    let palette = ThemePalette::for_theme(theme);

    let hinstance = unsafe { GetModuleHandleW(null()) };
    let class_name = to_wide(DLG_CLASS_NAME);
    let title = match mode {
        DialogMode::InitialSetup => to_wide("VeilLock - 设置解锁密码"),
        DialogMode::ChangePassword => to_wide("VeilLock - 修改解锁密码"),
    };

    let logical_w = 460;
    let logical_h = match mode {
        DialogMode::InitialSetup => 306,
        DialogMode::ChangePassword => 378,
    };
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU;
    let ex_style = WS_EX_TOPMOST;

    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class_name.as_ptr(),
            title.as_ptr(),
            style,
            0,
            0,
            logical_w,
            logical_h,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        )
    };
    if hwnd.is_null() {
        return Err("创建密码设置对话框失败".to_string());
    }

    apply_window_chrome(hwnd, !palette.is_light);

    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let dpi_scale = dpi as f32 / 96.0;
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: (logical_w as f32 * dpi_scale).round() as i32,
        bottom: (logical_h as f32 * dpi_scale).round() as i32,
    };
    unsafe {
        let _ = AdjustWindowRectExForDpi(&mut rc, style, 0, ex_style, dpi);
        let dlg_w = rc.right - rc.left;
        let dlg_h = rc.bottom - rc.top;
        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let screen_h = GetSystemMetrics(SM_CYSCREEN);
        let x = ((screen_w - dlg_w) / 2).max(20);
        let y = ((screen_h - dlg_h) / 2).max(20);
        SetWindowPos(hwnd, null_mut(), x, y, dlg_w, dlg_h, 0);
    }

    let font = create_dialog_font(15.0 * dpi_scale, FW_NORMAL as i32);
    let label_font = create_dialog_font(13.0 * dpi_scale, FW_MEDIUM as i32);
    let hint_font = create_dialog_font(12.5 * dpi_scale, FW_NORMAL as i32);
    let btn_font = create_dialog_font(14.0 * dpi_scale, FW_SEMIBOLD as i32);
    let edit_bg_brush = unsafe { CreateSolidBrush(palette.input_bg) };

    let ctx = DialogCtx {
        parent: hwnd,
        hinstance,
        font,
        dpi_scale,
    };
    let (old_edit, new_edit, confirm_edit, fields, hint_rect) = build_dialog_controls(ctx, mode);
    let first_focus_id = if !old_edit.is_null() {
        ID_OLD_EDIT
    } else {
        ID_NEW_EDIT
    };

    ACTIVE_DLG.with(|slot| {
        *slot.borrow_mut() = Some(DialogState {
            mode,
            existing_config,
            palette,
            old_edit,
            new_edit,
            confirm_edit,
            focused_id: first_focus_id,
            fields,
            hint_rect,
            font,
            label_font,
            hint_font,
            btn_font,
            edit_bg_brush,
            dpi_scale,
            result_password: None,
            finished: false,
        });
    });

    unsafe {
        ShowWindow(hwnd, SW_SHOWNORMAL);
        let first_focus = if !old_edit.is_null() {
            old_edit
        } else {
            new_edit
        };
        let _ = SetFocus(first_focus);

        let mut msg: MSG = std::mem::zeroed();
        while !is_dialog_finished() {
            let ret = GetMessageW(&mut msg, null_mut(), 0, 0);
            if ret == 0 {
                PostQuitMessage(msg.wParam as i32);
                break;
            }
            if ret < 0 {
                break;
            }
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    let result = ACTIVE_DLG.with(|slot| {
        let mut guard = slot.borrow_mut();
        if let Some(mut st) = guard.take() {
            unsafe {
                if !st.font.is_null() {
                    DeleteObject(st.font);
                }
                if !st.label_font.is_null() {
                    DeleteObject(st.label_font);
                }
                if !st.hint_font.is_null() {
                    DeleteObject(st.hint_font);
                }
                if !st.btn_font.is_null() {
                    DeleteObject(st.btn_font);
                }
                if !st.edit_bg_brush.is_null() {
                    DeleteObject(st.edit_bg_brush);
                }
            }
            st.result_password.take()
        } else {
            None
        }
    });

    Ok(result)
}

fn is_dialog_finished() -> bool {
    ACTIVE_DLG.with(|slot| slot.borrow().as_ref().is_none_or(|s| s.finished))
}

fn build_dialog_controls(
    ctx: DialogCtx,
    mode: DialogMode,
) -> (HWND, HWND, HWND, Vec<FieldFrame>, RECT) {
    let pad = 26;
    let field_w = 460 - pad * 2;
    let hint_rect = RECT {
        left: ctx.px(pad),
        top: ctx.px(20),
        right: ctx.px(460 - pad),
        bottom: ctx.px(62),
    };

    let mut y = 72;
    let mut fields = Vec::new();
    let mut old_edit = null_mut();

    if matches!(mode, DialogMode::ChangePassword) {
        let (hwnd, frame) = add_labeled_field(ctx, pad, y, field_w, ID_OLD_EDIT, "当前密码");
        old_edit = hwnd;
        fields.push(frame);
        y += 72;
    }

    let (new_edit, f_new) = add_labeled_field(ctx, pad, y, field_w, ID_NEW_EDIT, "新密码");
    fields.push(f_new);
    y += 72;

    let (confirm_edit, f_confirm) =
        add_labeled_field(ctx, pad, y, field_w, ID_CONFIRM_EDIT, "确认新密码");
    fields.push(f_confirm);
    y += 78;

    create_owner_button(ctx, "保存", 460 - pad - 196, y, 92, 36, IDOK as isize);
    create_owner_button(ctx, "取消", 460 - pad - 92, y, 92, 36, IDCANCEL as isize);

    (old_edit, new_edit, confirm_edit, fields, hint_rect)
}

fn add_labeled_field(
    ctx: DialogCtx,
    x: i32,
    y: i32,
    w: i32,
    id: isize,
    label: &'static str,
) -> (HWND, FieldFrame) {
    let label_rect = RECT {
        left: ctx.px(x),
        top: ctx.px(y),
        right: ctx.px(x + w),
        bottom: ctx.px(y + 20),
    };
    let box_rect = RECT {
        left: ctx.px(x),
        top: ctx.px(y + 24),
        right: ctx.px(x + w),
        bottom: ctx.px(y + 60),
    };
    let cls = to_wide("EDIT");
    let empty = to_wide("");
    let ctrl = unsafe {
        let h = CreateWindowExW(
            0,
            cls.as_ptr(),
            empty.as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | (ES_PASSWORD as u32) | (ES_AUTOHSCROLL as u32),
            box_rect.left + ctx.px(12),
            box_rect.top + ctx.px(8),
            (box_rect.right - box_rect.left) - ctx.px(24),
            ctx.px(22),
            ctx.parent,
            id as _,
            ctx.hinstance,
            null(),
        );
        if !h.is_null() {
            SendMessageW(h, WM_SETFONT, ctx.font as WPARAM, 1);
            SendMessageW(h, EM_SETLIMITTEXT, MAX_PASSWORD_LEN, 0);
        }
        h
    };
    (
        ctrl,
        FieldFrame {
            id,
            label,
            label_rect,
            box_rect,
        },
    )
}

fn create_owner_button(ctx: DialogCtx, text: &str, x: i32, y: i32, w: i32, h: i32, id: isize) {
    let cls = to_wide("BUTTON");
    let text_w = to_wide(text);
    unsafe {
        let ctrl = CreateWindowExW(
            0,
            cls.as_ptr(),
            text_w.as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | (BS_OWNERDRAW as u32),
            ctx.px(x),
            ctx.px(y),
            ctx.px(w),
            ctx.px(h),
            ctx.parent,
            id as _,
            ctx.hinstance,
            null(),
        );
        if !ctrl.is_null() {
            SendMessageW(ctrl, WM_SETFONT, ctx.font as WPARAM, 1);
        }
    }
}

fn read_edit_text(hwnd: HWND) -> String {
    if hwnd.is_null() {
        return String::new();
    }
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        let text = String::from_utf16_lossy(&buf[..copied.max(0) as usize]);
        for slot in &mut buf {
            std::ptr::write_volatile(slot, 0);
        }
        text
    }
}

fn wipe_edit_control(hwnd: HWND) {
    if !hwnd.is_null() {
        let empty = to_wide("");
        unsafe {
            let _ = SetWindowTextW(hwnd, empty.as_ptr());
        }
    }
}

fn create_dialog_font(height: f32, weight: i32) -> HFONT {
    let face = to_wide("Microsoft YaHei UI");
    unsafe {
        CreateFontW(
            -(height.round() as i32),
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

unsafe extern "system" fn dialog_wnd_proc(
    hwnd: HWND,
    msg: u32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_CTLCOLOREDIT => {
            let hdc = w_param as HDC;
            ACTIVE_DLG.with(|slot| {
                if let Some(s) = slot.borrow().as_ref() {
                    unsafe {
                        SetTextColor(hdc, s.palette.text);
                        SetBkColor(hdc, s.palette.input_bg);
                    }
                    s.edit_bg_brush as LRESULT
                } else {
                    0
                }
            })
        }
        WM_PAINT => {
            paint_dialog_bg(hwnd);
            0
        }
        WM_DRAWITEM => {
            let dis = unsafe { &*(l_param as *const DRAWITEMSTRUCT) };
            draw_modern_button(dis);
            1
        }
        WM_COMMAND => {
            let cmd_id = (w_param & 0xFFFF) as i32;
            let notify = ((w_param >> 16) & 0xFFFF) as u32;
            if notify == EN_SETFOCUS || notify == EN_KILLFOCUS {
                let changed = ACTIVE_DLG.with(|slot| {
                    if let Some(st) = slot.borrow_mut().as_mut() {
                        let next = if notify == EN_SETFOCUS {
                            cmd_id as isize
                        } else if st.focused_id == cmd_id as isize {
                            0
                        } else {
                            st.focused_id
                        };
                        if st.focused_id != next {
                            st.focused_id = next;
                            return true;
                        }
                    }
                    false
                });
                if changed {
                    unsafe {
                        let _ = InvalidateRect(hwnd, null(), 0);
                    }
                }
                return 0;
            }
            if cmd_id == IDOK {
                handle_ok(hwnd);
                return 0;
            }
            if cmd_id == IDCANCEL {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            ACTIVE_DLG.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    wipe_edit_control(st.old_edit);
                    wipe_edit_control(st.new_edit);
                    wipe_edit_control(st.confirm_edit);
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

fn paint_dialog_bg(hwnd: HWND) {
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        if hdc.is_null() {
            return;
        }
        let mut client = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let _ = GetClientRect(hwnd, &mut client);

        ACTIVE_DLG.with(|slot| {
            let guard = slot.borrow();
            let Some(st) = guard.as_ref() else {
                return;
            };
            let pal = st.palette;
            let bg = CreateSolidBrush(pal.win_bg);
            FillRect(hdc, &client, bg);
            DeleteObject(bg);

            SetBkMode(hdc, TRANSPARENT as i32);

            let radius_f = 10.0 * st.dpi_scale;

            // 顶部规则说明（自动换行，留足高度绝不裁切）
            let old_f = SelectObject(hdc, st.hint_font);
            SetTextColor(hdc, pal.subtext);
            let mut hrc = st.hint_rect;
            let hint_w =
                to_wide("密码支持 4~64 位英文、数字或半角符号，锁屏输入不受中文输入法影响。");
            DrawTextW(hdc, hint_w.as_ptr(), -1, &mut hrc, DT_LEFT | DT_WORDBREAK);

            // 字段标签与现代圆角输入框外框
            SelectObject(hdc, st.label_font);
            for field in &st.fields {
                SetTextColor(hdc, pal.text);
                let mut lrc = field.label_rect;
                let lw = to_wide(field.label);
                DrawTextW(
                    hdc,
                    lw.as_ptr(),
                    -1,
                    &mut lrc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );

                let focused = st.focused_id == field.id;
                let border_col = if focused {
                    pal.input_focus_bd
                } else {
                    pal.input_bd
                };
                let rc = field.box_rect;
                let bw = (rc.right - rc.left).max(1);
                let bh = (rc.bottom - rc.top).max(1);
                if let Some(mut box_surface) = AaSurface::new(hdc, bw, bh) {
                    box_surface.fill_rect(
                        RECT {
                            left: 0,
                            top: 0,
                            right: bw,
                            bottom: bh,
                        },
                        pal.win_bg,
                    );
                    box_surface.fill_rounded_rect(
                        RECT {
                            left: 0,
                            top: 0,
                            right: bw,
                            bottom: bh,
                        },
                        radius_f,
                        pal.input_bg,
                        border_col,
                        if focused { 2.0 } else { 1.0 },
                    );
                    box_surface.blit_to(hdc, rc.left, rc.top);
                }
            }

            SelectObject(hdc, old_f);
        });

        EndPaint(hwnd, &ps);
    }
}

fn draw_modern_button(dis: &DRAWITEMSTRUCT) {
    let hdc = dis.hDC;
    let rc = dis.rcItem;
    let is_ok = dis.CtlID as i32 == IDOK;
    let is_pressed = (dis.itemState & ODS_SELECTED) != 0;
    let is_focused = (dis.itemState & ODS_FOCUS) != 0;
    let pal = ACTIVE_DLG.with(|s| {
        s.borrow()
            .as_ref()
            .map(|st| st.palette)
            .unwrap_or_else(|| ThemePalette::for_theme(AppTheme::Dark))
    });

    let (fill, border, text_col) = if is_ok {
        let (r, g, b) = if is_pressed {
            pal.accent_press_left
        } else if is_focused {
            pal.accent_hover_left
        } else {
            pal.accent_left
        };
        (rgb(r, g, b), pal.accent_border, rgb(255, 255, 255))
    } else if is_pressed || is_focused {
        (
            pal.secondary_btn_hover_bg,
            pal.border_hover,
            pal.secondary_btn_text,
        )
    } else {
        (
            pal.secondary_btn_bg,
            pal.secondary_btn_bd,
            pal.secondary_btn_text,
        )
    };

    unsafe {
        let bw = (rc.right - rc.left).max(1);
        let bh = (rc.bottom - rc.top).max(1);
        if let Some(mut btn_surface) = AaSurface::new(hdc, bw, bh) {
            let local = RECT {
                left: 0,
                top: 0,
                right: bw,
                bottom: bh,
            };
            btn_surface.fill_rect(local, pal.win_bg);
            btn_surface.fill_rounded_rect(local, bh as f32 * 0.3, fill, border, 1.0);
            btn_surface.blit_to(hdc, rc.left, rc.top);
        }

        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, text_col);
        let btn_font = ACTIVE_DLG.with(|s| s.borrow().as_ref().map(|st| st.btn_font));
        let old_f = btn_font.map(|f| SelectObject(hdc, f));
        let mut tr = rc;
        let label = to_wide(if is_ok { "保存" } else { "取消" });
        DrawTextW(
            hdc,
            label.as_ptr(),
            -1,
            &mut tr,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        if let Some(prev) = old_f {
            SelectObject(hdc, prev);
        }
    }
}

fn handle_ok(hwnd: HWND) {
    let check_result: Result<String, String> = ACTIVE_DLG.with(|slot| {
        let guard = slot.borrow();
        let Some(st) = guard.as_ref() else {
            return Err("内部状态异常".to_string());
        };

        if matches!(st.mode, DialogMode::ChangePassword) {
            let mut old_pwd = read_edit_text(st.old_edit);
            let verified = match st.existing_config.as_ref() {
                Some(cfg) => cfg.verify_candidate(old_pwd.as_bytes()),
                None => Err("未加载当前密码配置".to_string()),
            };
            unsafe {
                zeroize_bytes(old_pwd.as_bytes_mut());
            }
            match verified {
                Ok(true) => {}
                Ok(false) => return Err("当前密码不正确，请重试".to_string()),
                Err(e) => return Err(format!("验证当前密码失败：{e}")),
            }
        }

        let mut new_pwd = read_edit_text(st.new_edit);
        let mut confirm_pwd = read_edit_text(st.confirm_edit);

        if let Err(reason) = validate_password_format(&new_pwd) {
            unsafe {
                zeroize_bytes(new_pwd.as_bytes_mut());
                zeroize_bytes(confirm_pwd.as_bytes_mut());
            }
            return Err(reason.to_string());
        }

        if new_pwd != confirm_pwd {
            unsafe {
                zeroize_bytes(new_pwd.as_bytes_mut());
                zeroize_bytes(confirm_pwd.as_bytes_mut());
            }
            return Err("两次输入的新密码不一致".to_string());
        }

        unsafe {
            zeroize_bytes(confirm_pwd.as_bytes_mut());
        }
        Ok(new_pwd)
    });

    match check_result {
        Ok(password) => {
            ACTIVE_DLG.with(|slot| {
                if let Some(st) = slot.borrow_mut().as_mut() {
                    st.result_password = Some(password);
                }
            });
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
        Err(msg) => {
            show_error_box(hwnd, "密码校验未通过", &msg);
        }
    }
}
