//! 系统托盘宿主窗口、全局热键、主控界面联动、锁屏生命周期调度、双通道键盘输入与后台密码验证。

use std::cell::RefCell;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmFlush;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, IsWindowVisible, KillTimer, MF_CHECKED,
    MF_DEFAULT, MF_GRAYED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, PBT_APMRESUMEAUTOMATIC,
    PBT_APMRESUMESUSPEND, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW,
    SetForegroundWindow, SetTimer, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TrackPopupMenu, WM_COMMAND,
    WM_DESTROY, WM_DISPLAYCHANGE, WM_ENDSESSION, WM_HOTKEY, WM_INPUT, WM_LBUTTONDBLCLK,
    WM_POWERBROADCAST, WM_RBUTTONUP, WM_TIMER, WNDCLASSEXW,
};

use crate::autostart::{is_autostart_enabled, set_autostart_enabled};
use crate::config::{AppConfig, AppTheme, LockBackground, save_config};
use crate::display_session::{
    ForegroundLockTimeoutGuard, VirtualDisplaySession, active_mtt_vdd_device_names,
    capture_pre_lock_foreground_window, cleanup_legacy_dwm_mode_change_policy,
    current_primary_physical_device_name, enforce_unlocked_warm_vdd_guard, ensure_vdd_warm_parked,
    flush_pending_client_animation_restore, has_any_active_physical_monitor,
    is_warm_vdd_guard_needed, prepare_vdd_for_warm_park, recover_display_if_needed,
    refresh_warm_vdd_after_display_change, restore_saved_foreground_if_valid, teardown_warm_vdd,
};
use crate::input_hook::{
    InputHookGuard, RawKeyboardGuard, current_monotonic_ms, is_key_physically_down,
    last_ll_keyboard_event_ms, ll_keyboard_keydown_seq, parse_raw_keyboard_event,
    read_toggle_key_states, release_held_modifiers, should_reinstall_hook_on_raw_keydown,
};
use crate::keyboard_filter::{
    EnableFeatureOutcome, KeyboardFilterStatus, enable_windows_keyboard_filter_feature,
    query_status, request_system_restart, set_system_cad_block_async, set_system_cad_block_sync,
    try_start_service,
};
use crate::main_window::{MainControlWindow, MainWindowSnapshot};
use crate::messages::{
    UI_ACTION_CHANGE_PASSWORD, UI_ACTION_CHECK_UPDATE, UI_ACTION_EXIT, UI_ACTION_LOCK_NOW,
    UI_ACTION_OPEN_REPO, UI_ACTION_SELECT_BACKGROUND, UI_ACTION_SELECT_THEME, UI_ACTION_SELF_TEST,
    UI_ACTION_TOGGLE_AUTOSTART, UI_ACTION_TOGGLE_CAD_BLOCK, UI_ACTION_TOGGLE_FOLLOW_SYSTEM_THEME,
    UI_ACTION_TOGGLE_KEEP_AWAKE, UI_ACTION_TOGGLE_VIRTUAL_DISPLAY_MODE,
    UI_ACTION_TOGGLE_WIN_L_TAKEOVER, WM_APP_DISPLAY_CHANGE, WM_APP_KBD_FILTER_ENABLE_DONE,
    WM_APP_LOCK_TICK, WM_APP_PHYS_KEY, WM_APP_PHYS_MOUSE_BLOCKED, WM_APP_REQUEST_LOCK,
    WM_APP_SHELL_FLYOUT_CHECK, WM_APP_TRAY_ICON, WM_APP_UI_ACTION, WM_APP_UPDATE_CHECK_DONE,
    WM_APP_UPDATE_DOWNLOAD_DONE, WM_APP_VDD_INSTALL_DONE, WM_APP_VDD_MIGRATE_WINDOWS,
    WM_APP_VDD_WARM_SYNC, WM_APP_VERIFY_RESULT,
};
use crate::overlay::{
    PrivacyOverlay, clear_backdrop_cache, prewarm_backdrops_for_current_monitors,
    set_flyout_check_enabled,
};
use crate::password_dialog::prompt_change_password;
use crate::self_test::run_live_capture_and_clickthrough_self_test;
use crate::shell_flyout::{
    FlyoutDismissState, ShellFlyoutGuard, clear_pending_flyout_check,
    dismiss_open_shell_flyouts_guarded_with_target,
    dismiss_open_shell_flyouts_on_lock_entry_with_target,
};
use crate::theme::resolve_effective_theme;
use crate::uiaccess::{allow_uipi_messages, has_uiaccess_token};
use crate::unlock_state::{KeyProcessOutcome, KeySource, UnlockState};
use crate::updater::{
    DownloadedInstaller, PROJECT_REPO_URL, RELEASES_PAGE_URL, UpdateCheckOutcome,
    check_latest_release, download_release_installer, launch_installer_for_upgrade,
    open_release_page, summarize_release_notes,
};
use crate::virtual_display::{MTT_VDD_VERSION, install_mtt_vdd_driver, query_mtt_vdd_status};
use crate::win_l_takeover::{
    WinLHookGuard, apply_disable_lock_policy, restore_disable_lock_policy,
};
use crate::win_util::{
    is_elevated, is_foreground_window_elevated, load_app_icon, relaunch_as_admin, set_keep_awake,
    show_confirm_box_with_labels, show_error_box, show_info_box, to_wide,
};

pub const SHOW_MAIN_WINDOW_MSG_NAME: &str = "VeilLock_ShowMainWindow_v1";

const TRAY_CLASS_NAME: &str = "VeilLock_TrayHostClass";
const TRAY_ICON_ID: u32 = 1;
const LOCK_HOTKEY_ID: i32 = 1;
const WARM_VDD_GUARD_TIMER_ID: usize = 201;
const WARM_VDD_GUARD_INTERVAL_MS: u32 = 150;

fn spawn_backdrop_prewarm(background: LockBackground) {
    let _ = std::thread::Builder::new()
        .name("veillock-bg-prewarm".to_string())
        .spawn(move || {
            prewarm_backdrops_for_current_monitors(background);
        });
}

#[allow(dead_code)]
fn spawn_vdd_warm_prepare(hwnd: HWND) {
    let hwnd_raw = hwnd as isize;
    let _ = std::thread::Builder::new()
        .name("veillock-vdd-warm".to_string())
        .spawn(move || {
            let ready = prepare_vdd_for_warm_park();
            unsafe {
                let _ = PostMessageW(
                    hwnd_raw as HWND,
                    WM_APP_VDD_WARM_SYNC,
                    usize::from(ready),
                    0,
                );
            }
        });
}

fn spawn_vdd_driver_install(hwnd: HWND, silent_auto: bool) {
    let hwnd_raw = hwnd as isize;
    let _ = std::thread::Builder::new()
        .name("veillock-vdd-install".to_string())
        .spawn(move || {
            let res = install_mtt_vdd_driver();
            let boxed_ptr = Box::into_raw(Box::new(res));
            let posted = unsafe {
                PostMessageW(
                    hwnd_raw as HWND,
                    WM_APP_VDD_INSTALL_DONE,
                    usize::from(silent_auto),
                    boxed_ptr as LPARAM,
                )
            };
            if posted == 0 {
                unsafe {
                    drop(Box::from_raw(boxed_ptr));
                }
            }
        });
}

const MENU_OPEN_MAIN: usize = 3000;
const MENU_LOCK_NOW: usize = 3001;
const MENU_SELF_TEST: usize = 3002;
const MENU_TOGGLE_KEEP_AWAKE: usize = 3003;
const MENU_CHANGE_PASSWORD: usize = 3004;
const MENU_RELAUNCH_ADMIN: usize = 3005;
const MENU_EXIT: usize = 3006;
const MENU_CHECK_UPDATE: usize = 3007;

const VERIFY_FAILED: usize = 0;
const VERIFY_MATCHED: usize = 1;
const VERIFY_ERROR: usize = 2;

static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static SHOW_MAIN_MSG: AtomicU32 = AtomicU32::new(0);

struct AppRuntime {
    hwnd: HWND,
    config_path: PathBuf,
    config: AppConfig,
    autostart_enabled: bool,
    hotkey_registered: bool,
    win_l_policy_active: bool,
    win_l_hook: Option<WinLHookGuard>,
    shutting_down: bool,
    locked: bool,
    main_window: Option<MainControlWindow>,
    virtual_display_session: Option<VirtualDisplaySession>,
    overlay: Option<PrivacyOverlay>,
    hook: Option<InputHookGuard>,
    raw_keyboard: Option<RawKeyboardGuard>,
    flyout_guard: Option<ShellFlyoutGuard>,
    fg_lock_guard: Option<ForegroundLockTimeoutGuard>,
    flyout_dismiss_state: FlyoutDismissState,
    last_hook_reinstall_ms: u64,
    last_seen_ll_keydown_seq: u64,
    pre_lock_foreground: Option<(isize, u32)>,
    unlock_state: UnlockState,
    verify_seq: usize,
    verify_in_flight: bool,
    kbd_filter_enabling: bool,
    vdd_installing: bool,
    vdd_driver_ready: bool,
    warm_guard_timer_active: bool,
    warm_guard_tick: u32,
    last_tray_tip: &'static str,
    update_busy: bool,
    dialog_open: bool,
    menu_open: bool,
}

thread_local! {
    static APP: RefCell<Option<AppRuntime>> = const { RefCell::new(None) };
}

impl AppRuntime {
    fn is_win_l_takeover_active(&self) -> bool {
        self.win_l_policy_active && (self.win_l_hook.is_some() || self.locked)
    }

    fn set_warm_guard_timer(&mut self, active: bool) {
        if active == self.warm_guard_timer_active {
            return;
        }
        if active {
            let id = unsafe {
                SetTimer(
                    self.hwnd,
                    WARM_VDD_GUARD_TIMER_ID,
                    WARM_VDD_GUARD_INTERVAL_MS,
                    None,
                )
            };
            self.warm_guard_timer_active = id != 0;
            self.warm_guard_tick = 0;
        } else {
            unsafe {
                let _ = KillTimer(self.hwnd, WARM_VDD_GUARD_TIMER_ID);
            }
            self.warm_guard_timer_active = false;
        }
    }

    fn sync_warm_vdd_guard_timer(&mut self) {
        let should_run = !self.locked
            && !self.shutting_down
            && self.config.virtual_display_mode_enabled
            && is_warm_vdd_guard_needed();
        self.set_warm_guard_timer(should_run);
    }

    /// 当「虚拟屏扩展模式」启用时：仅静默确保 `MttVDD` 驱动就绪（用于无物理屏断电/无头场景兜底），
    /// 有物理屏时绝不主动调用 `SetDisplayConfig` 挂载虚拟屏，彻底根除安装/启动/锁屏/解锁的收缩动画与黑屏。
    fn schedule_warm_vdd_or_auto_install(&mut self) {
        if self.locked || self.shutting_down || !self.config.virtual_display_mode_enabled {
            return;
        }
        self.vdd_driver_ready = query_mtt_vdd_status().is_installed();
        if !self.vdd_driver_ready && !self.vdd_installing {
            self.vdd_installing = true;
            self.sync_main_window();
            self.show_tray_balloon(
                "正在自动配置虚拟屏驱动",
                "虚拟屏扩展模式已默认开启，正在后台自动部署 MttVDD 驱动；如不使用可在安全设置中关闭。",
            );
            spawn_vdd_driver_install(self.hwnd, true);
        }
    }

    fn main_window_snapshot(&self) -> MainWindowSnapshot {
        MainWindowSnapshot {
            keep_awake: self.config.keep_awake_while_locked,
            autostart_enabled: self.autostart_enabled,
            kbd_filter_status: query_status(),
            kbd_filter_enabling: self.kbd_filter_enabling,
            update_busy: self.update_busy,
            background: self.config.lock_background,
            app_theme: self.config.app_theme,
            follow_system_theme: self.config.follow_system_theme,
            hotkey_registered: self.hotkey_registered,
            win_l_takeover_enabled: self.config.win_l_takeover_enabled,
            win_l_takeover_active: self.is_win_l_takeover_active(),
            virtual_display_mode_enabled: self.config.virtual_display_mode_enabled,
            virtual_display_driver_ready: self.vdd_driver_ready,
            vdd_installing: self.vdd_installing,
        }
    }

    fn sync_main_window(&self) {
        if let Some(win) = self.main_window.as_ref() {
            win.update_snapshot(self.main_window_snapshot());
        }
    }

    fn show_main_window(&self) {
        if self.locked {
            return;
        }
        if let Some(win) = self.main_window.as_ref() {
            win.update_snapshot(self.main_window_snapshot());
            win.show_and_focus();
        }
    }

    fn hide_main_window(&self) {
        if let Some(win) = self.main_window.as_ref() {
            win.hide();
        }
    }

    fn register_lock_hotkey(&mut self) {
        self.register_lock_hotkey_inner(true);
    }

    fn register_lock_hotkey_inner(&mut self, sync_ui: bool) {
        if self.hotkey_registered || !query_status().is_ready() {
            return;
        }
        let ok = unsafe {
            RegisterHotKey(
                self.hwnd,
                LOCK_HOTKEY_ID,
                self.config.hotkey_modifiers | MOD_NOREPEAT,
                self.config.hotkey_vk,
            )
        };
        self.hotkey_registered = ok != 0;
        if sync_ui {
            self.sync_main_window();
        }
    }

    fn unregister_lock_hotkey(&mut self) {
        if self.hotkey_registered {
            unsafe {
                let _ = UnregisterHotKey(self.hwnd, LOCK_HOTKEY_ID);
            }
            self.hotkey_registered = false;
        }
    }

    /// 根据配置与系统防护就绪状态同步 Win+L 接管（未启用或防护未就绪时必须恢复系统锁屏策略）。
    fn sync_win_l_takeover(&mut self) -> Result<(), String> {
        if self.shutting_down {
            return Ok(());
        }
        if !self.config.win_l_takeover_enabled || !query_status().is_ready() {
            return self.deactivate_win_l_takeover();
        }
        if self.locked {
            if !self.win_l_policy_active {
                apply_disable_lock_policy()?;
                self.win_l_policy_active = true;
                self.sync_main_window();
            }
            return Ok(());
        }
        if !self.win_l_policy_active {
            apply_disable_lock_policy()?;
            self.win_l_policy_active = true;
        }
        if self.win_l_hook.is_none() {
            match WinLHookGuard::install(self.hwnd) {
                Ok(guard) => {
                    self.win_l_hook = Some(guard);
                }
                Err(err) => {
                    self.win_l_policy_active = false;
                    let _ = restore_disable_lock_policy();
                    self.sync_main_window();
                    return Err(err);
                }
            }
        }
        self.update_tray_tip();
        self.sync_main_window();
        Ok(())
    }

    fn pause_win_l_hook(&mut self) {
        self.win_l_hook = None;
    }

    fn deactivate_win_l_takeover(&mut self) -> Result<(), String> {
        self.win_l_hook = None;
        self.win_l_policy_active = false;
        let res = restore_disable_lock_policy();
        self.update_tray_tip();
        self.sync_main_window();
        res
    }

    fn background_install_busy_reason(&self) -> Option<&'static str> {
        if self.vdd_installing {
            Some("正在下载并安装 MttVDD 虚拟显示器驱动，请等待安装完成后再执行此操作。")
        } else if self.kbd_filter_enabling {
            Some("正在开启系统按键防护组件，请等待配置完成后再执行此操作。")
        } else {
            None
        }
    }

    fn shutdown_cleanup(&mut self) {
        self.shutting_down = true;
        self.set_warm_guard_timer(false);
        self.exit_lock();
        teardown_warm_vdd(false);
        cleanup_legacy_dwm_mode_change_policy();
        flush_pending_client_animation_restore();
        let _ = set_system_cad_block_sync(false);
        clear_backdrop_cache();
        self.main_window = None;
        self.unregister_lock_hotkey();
        let _ = self.deactivate_win_l_takeover();
        self.remove_tray_icon();
        crate::diag::log("shutdown_cleanup COMPLETE");
        crate::diag::flush();
    }

    fn tray_tooltip_text(&self) -> &'static str {
        if self.is_win_l_takeover_active() {
            "VeilLock（双击打开界面 · Win+L / Ctrl+Alt+L 锁定）"
        } else {
            "VeilLock（双击打开界面 · Ctrl+Alt+L 锁定）"
        }
    }

    fn update_tray_tip(&mut self) {
        let tip = self.tray_tooltip_text();
        if self.last_tray_tip == tip {
            return;
        }
        self.last_tray_tip = tip;
        let mut nid = build_tray_nid(self.hwnd);
        nid.uFlags = NIF_TIP;
        copy_wide_trunc(&mut nid.szTip, tip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn add_tray_icon(&self, balloon: Option<(&str, &str)>) {
        let mut nid = build_tray_nid(self.hwnd);
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        copy_wide_trunc(&mut nid.szTip, self.tray_tooltip_text());
        if let Some((title, info)) = balloon {
            nid.uFlags |= NIF_INFO;
            nid.dwInfoFlags = NIIF_INFO;
            copy_wide_trunc(&mut nid.szInfoTitle, title);
            copy_wide_trunc(&mut nid.szInfo, info);
        }
        unsafe {
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        }
    }

    fn show_tray_balloon(&self, title: &str, info: &str) {
        let mut nid = build_tray_nid(self.hwnd);
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_INFO;
        copy_wide_trunc(&mut nid.szInfoTitle, title);
        copy_wide_trunc(&mut nid.szInfo, info);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn remove_tray_icon(&self) {
        let nid = build_tray_nid(self.hwnd);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }

    fn enter_lock(&mut self, trigger_vk: Option<u32>) -> Result<(), (&'static str, String)> {
        self.enter_lock_with_protection_ready(trigger_vk, query_status().is_ready())
    }

    fn enter_lock_with_protection_ready(
        &mut self,
        trigger_vk: Option<u32>,
        protection_ready: bool,
    ) -> Result<(), (&'static str, String)> {
        if self.locked || self.dialog_open || self.menu_open {
            return Ok(());
        }
        if !protection_ready {
            return Err((
                "请先完成系统防护初始化",
                "系统按键防护尚未就绪，暂无法进入隐私锁屏。\n\n\
                 请先在主界面点击「一键开启防护」，并在重启电脑后即可开始使用。"
                    .to_string(),
            ));
        }

        let t_lock = Instant::now();
        // 在隐藏主控窗口前先快照用户当前最前端业务窗口
        let pre_lock_fg = capture_pre_lock_foreground_window();
        let physical_present = has_any_active_physical_monitor();
        let use_headless_vdd = self.config.virtual_display_mode_enabled && !physical_present;
        let uiaccess_ready = has_uiaccess_token();
        crate::diag::log(&format!(
            "enter_lock START trigger_vk={trigger_vk:?} vdd_mode={} phys_present={physical_present} headless_vdd={use_headless_vdd} uiaccess={uiaccess_ready} bg={:?} pre_fg={pre_lock_fg:?}",
            self.config.virtual_display_mode_enabled, self.config.lock_background
        ));
        self.set_warm_guard_timer(false);
        self.hide_main_window();
        if !uiaccess_ready && !use_headless_vdd {
            dismiss_open_shell_flyouts_on_lock_entry_with_target(pre_lock_fg);
        }

        let now = Instant::now();
        let (caps, num) = read_toggle_key_states();
        let held_trigger = trigger_vk.filter(|&vk| is_key_physically_down(vk));
        let elevated_warning = is_foreground_window_elevated();
        self.unlock_state
            .reset_for_lock(caps, num, held_trigger, elevated_warning, now);

        self.unregister_lock_hotkey();
        self.pause_win_l_hook();

        if self.config.keep_awake_while_locked {
            set_keep_awake(true);
        }

        // 先挂载独立高优先级键鼠钩子（快照当前已物理按下的修饰键以便放行配对 KEYUP），
        // 再注入释放修饰键，杜绝中间竞态漏键或物理 KEYUP 被吞导致 Win 键卡滞
        let hook = match InputHookGuard::install(self.hwnd, true) {
            Ok(h) => h,
            Err(err) => {
                set_keep_awake(false);
                self.register_lock_hotkey();
                let _ = self.sync_win_l_takeover();
                self.sync_warm_vdd_guard_timer();
                return Err(("无法锁定物理键鼠", err));
            }
        };
        release_held_modifiers(trigger_vk);

        let raw_keyboard = RawKeyboardGuard::register(self.hwnd).ok();

        let initial_view = self
            .unlock_state
            .view_model(now, self.config.lock_background);
        let (virtual_display_session, overlay) = if use_headless_vdd {
            // 仅当全部物理显示器断电/拔除（无头模式）时才挂载 MttVDD 虚拟主屏承接桌面渲染
            set_flyout_check_enabled(false);
            let initial_excluded = active_mtt_vdd_device_names();
            let initial_primary_phys = current_primary_physical_device_name();
            let mut ov_opt = PrivacyOverlay::show_for_device_filter(
                self.hwnd,
                initial_view.clone(),
                &initial_excluded,
                initial_primary_phys.as_deref(),
            )
            .ok();
            let notify_view = initial_view.clone();
            let session = match VirtualDisplaySession::enter_with_notify(
                pre_lock_fg,
                |virt_dev, pref_primary| {
                    if let Some(ov) = ov_opt.as_mut() {
                        ov.update_excluded_devices(&[virt_dev.to_string()]);
                        ov.update_preferred_primary_device(pref_primary);
                        ov.sync_monitors_and_topmost(notify_view.clone());
                    }
                },
            ) {
                Ok(s) => s,
                Err(err) => {
                    drop(ov_opt);
                    set_flyout_check_enabled(true);
                    drop(raw_keyboard);
                    drop(hook);
                    set_keep_awake(false);
                    self.register_lock_hotkey();
                    let _ = self.sync_win_l_takeover();
                    self.sync_warm_vdd_guard_timer();
                    return Err(("无法启动无头虚拟屏模式", err));
                }
            };
            if let Some(ov) = ov_opt.as_mut() {
                ov.update_excluded_devices(std::slice::from_ref(&session.virtual_device_name));
                ov.update_preferred_primary_device(session.preferred_clock_device.as_deref());
                ov.sync_monitors_and_topmost(initial_view);
            }
            (Some(session), ov_opt)
        } else {
            // 有物理显示器在线：直接以 ZBID_UIACCESS(2) + WDA_EXCLUDEFROMCAPTURE 覆盖全部物理屏（0 切屏、0 黑屏、0 收缩、0 窗口位移）
            let excluded = active_mtt_vdd_device_names();
            let ov = match PrivacyOverlay::show_for_device_filter(
                self.hwnd,
                initial_view,
                &excluded,
                None,
            ) {
                Ok(ov) => ov,
                Err(err) => {
                    drop(raw_keyboard);
                    drop(hook);
                    set_keep_awake(false);
                    self.register_lock_hotkey();
                    let _ = self.sync_win_l_takeover();
                    self.sync_warm_vdd_guard_timer();
                    return Err(("无法启动隐私锁定", err));
                }
            };
            set_flyout_check_enabled(!ov.all_in_uiaccess_band());
            (None, Some(ov))
        };

        let in_uiaccess_band = overlay
            .as_ref()
            .is_some_and(PrivacyOverlay::all_in_uiaccess_band);
        // 遮罩位于 ZBID_UIACCESS(2) 最高段时已物理压住开始菜单/通知中心，不挂载运行期自动收起钩子，
        // 确保远程操控点击开始菜单、搜索栏、托盘或通知中心绝不会被自动收回；仅非提权回退至 ZBID_DESKTOP(1) 时启用兜底收起。
        let flyout_guard = if virtual_display_session.is_none() && !in_uiaccess_band {
            let guard = ShellFlyoutGuard::install(self.hwnd).ok();
            dismiss_open_shell_flyouts_on_lock_entry_with_target(pre_lock_fg);
            guard
        } else {
            None
        };
        let fg_lock_guard = Some(ForegroundLockTimeoutGuard::enter_zero_timeout());

        // 防护就绪后锁屏期间始终激活内核级 Ctrl+Alt+Del / Win+L / Shift+Ctrl+Esc 拦截
        set_system_cad_block_async(true);

        let has_vdd_session = virtual_display_session.is_some();
        self.virtual_display_session = virtual_display_session;
        self.overlay = overlay;
        self.hook = Some(hook);
        self.raw_keyboard = raw_keyboard;
        self.flyout_guard = flyout_guard;
        self.fg_lock_guard = fg_lock_guard;
        self.flyout_dismiss_state = FlyoutDismissState::default();
        self.last_hook_reinstall_ms = current_monotonic_ms();
        self.last_seen_ll_keydown_seq = ll_keyboard_keydown_seq();
        self.pre_lock_foreground = pre_lock_fg;
        self.locked = true;
        self.verify_in_flight = false;
        if has_vdd_session {
            unsafe {
                let _ = PostMessageW(self.hwnd, WM_APP_VDD_MIGRATE_WINDOWS, 0, 0);
            }
        }
        crate::diag::log(&format!(
            "enter_lock COMPLETE uiaccess_band={in_uiaccess_band} vdd_session={has_vdd_session} total_ms={}",
            t_lock.elapsed().as_millis()
        ));
        Ok(())
    }

    fn exit_lock(&mut self) {
        if !self.locked {
            return;
        }
        let t_unlock = Instant::now();
        crate::diag::log("exit_lock START");
        self.locked = false;
        self.verify_in_flight = false;
        self.verify_seq = self.verify_seq.wrapping_add(1);
        let saved_fg = self.pre_lock_foreground.take();
        set_flyout_check_enabled(false);
        // 正常解锁改走串行后台解除，避免同步 PowerShell CIM 阻塞解锁画面 0.5~2s
        set_system_cad_block_async(false);
        self.fg_lock_guard = None;
        self.flyout_guard = None;
        self.flyout_dismiss_state = FlyoutDismissState::default();
        self.raw_keyboard = None;
        self.hook = None;
        self.last_hook_reinstall_ms = 0;
        // 解锁卸钩后立即清理可能残留按下态的系统修饰键（Win/Ctrl/Alt/Shift），避免解锁后按 D/M 误触最小化或快捷键错乱
        release_held_modifiers(None);
        if let Some(mut session) = self.virtual_display_session.take() {
            // 若曾进入无头虚拟屏会话，保持遮罩覆盖直到拓扑/窗口恢复与 DwmFlush 完成，绝不提前暴露半成品桌面
            if self.shutting_down {
                session.restore_sync();
            } else {
                session.restore(false);
                unsafe {
                    let _ = DwmFlush();
                }
            }
            self.overlay = None;
        } else {
            // 零切屏主路径：底层业务窗口位置、大小、Z 序与焦点全程未动，销毁遮罩瞬间即 100% 呈现锁屏前原貌
            self.overlay = None;
            if !self.shutting_down {
                restore_saved_foreground_if_valid(saved_fg);
            }
        }
        self.unlock_state.clear_on_unlock();
        set_keep_awake(false);
        self.register_lock_hotkey_inner(false);
        if !self.shutting_down {
            let _ = self.sync_win_l_takeover();
            self.sync_warm_vdd_guard_timer();
        } else {
            self.sync_main_window();
        }
        crate::diag::log(&format!(
            "exit_lock COMPLETE total_ms={}",
            t_unlock.elapsed().as_millis()
        ));
    }

    fn maybe_self_heal_low_level_hook(&mut self) {
        let cur_ll_seq = ll_keyboard_keydown_seq();
        let now_ms = current_monotonic_ms();
        let last_ll_ms = last_ll_keyboard_event_ms();
        if !should_reinstall_hook_on_raw_keydown(
            cur_ll_seq,
            self.last_seen_ll_keydown_seq,
            now_ms,
            last_ll_ms,
            self.last_hook_reinstall_ms,
        ) {
            self.last_seen_ll_keydown_seq = cur_ll_seq;
            return;
        }
        self.last_hook_reinstall_ms = now_ms;
        crate::diag::log(&format!(
            "tray self-heal low-level hook seq={cur_ll_seq} now_ms={now_ms} last_ll_ms={last_ll_ms}"
        ));
        let old_guard = self.hook.take();
        match InputHookGuard::reinstall_inheriting(self.hwnd, old_guard) {
            Ok(rebuilt) => {
                self.hook = Some(rebuilt);
                self.last_seen_ll_keydown_seq = ll_keyboard_keydown_seq();
            }
            Err(err) => {
                crate::diag::log(&format!("tray self-heal low-level hook FAILED: {err}"));
            }
        }
    }

    fn handle_power_resume(&mut self, event: usize) {
        crate::diag::log(&format!(
            "WM_POWERBROADCAST resume event=0x{event:X} locked={}",
            self.locked
        ));
        if !self.locked {
            if self.config.win_l_takeover_enabled {
                let _ = self.sync_win_l_takeover();
            }
            if self.config.virtual_display_mode_enabled {
                self.schedule_warm_vdd_or_auto_install();
            }
            return;
        }
        if self.config.keep_awake_while_locked {
            set_keep_awake(true);
        }
        let now_ms = current_monotonic_ms();
        if now_ms.saturating_sub(self.last_hook_reinstall_ms) >= 1_000 {
            self.last_hook_reinstall_ms = now_ms;
            let old_guard = self.hook.take();
            match InputHookGuard::reinstall_inheriting(self.hwnd, old_guard) {
                Ok(rebuilt) => {
                    self.hook = Some(rebuilt);
                    self.last_seen_ll_keydown_seq = ll_keyboard_keydown_seq();
                }
                Err(err) => {
                    crate::diag::log(&format!(
                        "power resume reinstall low-level hook FAILED: {err}"
                    ));
                }
            }
        }
        self.handle_display_change();
    }

    fn handle_physical_key(&mut self, vk: u32, is_down: bool, source: KeySource) {
        if !self.locked {
            return;
        }
        if is_down {
            match source {
                KeySource::LowLevelHook => {
                    self.last_seen_ll_keydown_seq = ll_keyboard_keydown_seq();
                }
                KeySource::RawInput => {
                    self.maybe_self_heal_low_level_hook();
                }
            }
        }
        let now = Instant::now();
        if self.verify_in_flight {
            self.unlock_state
                .sync_modifier_only(vk, is_down, source, now);
            return;
        }

        match self
            .unlock_state
            .handle_physical_key(vk, is_down, source, now)
        {
            KeyProcessOutcome::NoChange => {}
            KeyProcessOutcome::Redraw => {
                self.refresh_overlay(now);
            }
            KeyProcessOutcome::Submit(raw_bytes) => {
                self.refresh_overlay(now);
                self.spawn_verify_worker(raw_bytes);
            }
        }
    }

    fn handle_lock_tick(&mut self) {
        if !self.locked {
            return;
        }
        if let Some(session) = self.virtual_display_session.as_mut() {
            session.enforce_cursor_and_taskbars();
        }
        let now = Instant::now();
        let elevated_warning = is_foreground_window_elevated();
        if self.unlock_state.tick(now, elevated_warning) {
            self.refresh_overlay(now);
        }
    }

    fn handle_display_change(&mut self) {
        crate::diag::log(&format!("WM_APP_DISPLAY_CHANGE locked={}", self.locked));
        if !self.locked {
            return;
        }
        let renamed_vdd = self
            .virtual_display_session
            .as_mut()
            .and_then(|session| session.refresh_after_display_change());
        let now = Instant::now();
        let view = self
            .unlock_state
            .view_model(now, self.config.lock_background);
        if let Some(overlay) = self.overlay.as_mut() {
            if let Some(new_name) = renamed_vdd {
                overlay.update_excluded_devices(&[new_name]);
            }
            overlay.sync_monitors_and_topmost(view);
        }
    }

    fn handle_physical_mouse_blocked(&mut self) {
        if !self.locked {
            return;
        }
        let now = Instant::now();
        if self.unlock_state.note_physical_mouse_blocked(now) {
            self.refresh_overlay(now);
        }
        if let Some(overlay) = self.overlay.as_ref() {
            overlay.ensure_topmost();
        }
    }

    fn handle_shell_flyout_check(&mut self) {
        clear_pending_flyout_check();
        if !self.locked || self.virtual_display_session.is_some() {
            return;
        }
        if self
            .overlay
            .as_ref()
            .is_some_and(PrivacyOverlay::all_in_uiaccess_band)
        {
            return;
        }
        if dismiss_open_shell_flyouts_guarded_with_target(
            &mut self.flyout_dismiss_state,
            self.pre_lock_foreground,
        ) && let Some(overlay) = self.overlay.as_ref()
        {
            overlay.ensure_topmost();
        }
    }

    fn spawn_verify_worker(&mut self, raw_bytes: Vec<u8>) {
        self.verify_seq = self.verify_seq.wrapping_add(1);
        let seq = self.verify_seq;
        self.verify_in_flight = true;

        let candidate = UnlockState::wrap_candidate(raw_bytes);
        let cfg = self.config.clone();
        let hwnd_raw = self.hwnd as isize;

        std::thread::spawn(move || {
            let code = match cfg.verify_candidate(candidate.as_slice()) {
                Ok(true) => VERIFY_MATCHED,
                Ok(false) => VERIFY_FAILED,
                Err(_) => VERIFY_ERROR,
            };
            drop(candidate);
            unsafe {
                let _ = PostMessageW(hwnd_raw as HWND, WM_APP_VERIFY_RESULT, code, seq as LPARAM);
            }
        });
    }

    fn handle_verify_result(&mut self, code: usize, seq: usize) {
        if !self.locked || seq != self.verify_seq {
            return;
        }
        self.verify_in_flight = false;
        let now = Instant::now();
        match code {
            VERIFY_MATCHED => {
                self.exit_lock();
            }
            _ => {
                self.unlock_state.record_verification_failure(now);
                self.refresh_overlay(now);
            }
        }
    }

    fn refresh_overlay(&self, now: Instant) {
        if let Some(overlay) = self.overlay.as_ref() {
            overlay.update_view(
                self.unlock_state
                    .view_model(now, self.config.lock_background),
            );
        }
    }
}

pub fn run_tray_app(
    config_path: PathBuf,
    config: AppConfig,
    start_minimized: bool,
) -> Result<(), String> {
    let hinstance = unsafe { GetModuleHandleW(null()) };
    let class_name = to_wide(TRAY_CLASS_NAME);
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(tray_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: load_app_icon(48, 48),
        hCursor: null_mut(),
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: load_app_icon(16, 16),
    };
    if unsafe { RegisterClassExW(&wc) } == 0 {
        return Err("注册托盘主窗口类失败".to_string());
    }

    let title = to_wide("VeilLock Host");
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        )
    };
    if hwnd.is_null() {
        return Err("创建托盘隐藏窗口失败".to_string());
    }

    let taskbar_msg_name = to_wide("TaskbarCreated");
    let taskbar_msg = unsafe { RegisterWindowMessageW(taskbar_msg_name.as_ptr()) };
    TASKBAR_CREATED_MSG.store(taskbar_msg, Ordering::Release);
    let show_main_msg_name = to_wide(SHOW_MAIN_WINDOW_MSG_NAME);
    let show_main_msg = unsafe { RegisterWindowMessageW(show_main_msg_name.as_ptr()) };
    SHOW_MAIN_MSG.store(show_main_msg, Ordering::Release);
    allow_uipi_messages(
        hwnd,
        &[taskbar_msg, show_main_msg, WM_APP_TRAY_ICON, WM_COMMAND],
    );

    let mut runtime = AppRuntime {
        hwnd,
        config_path,
        config,
        autostart_enabled: is_autostart_enabled(),
        hotkey_registered: false,
        win_l_policy_active: false,
        win_l_hook: None,
        shutting_down: false,
        locked: false,
        main_window: None,
        virtual_display_session: None,
        overlay: None,
        hook: None,
        raw_keyboard: None,
        flyout_guard: None,
        fg_lock_guard: None,
        flyout_dismiss_state: FlyoutDismissState::default(),
        last_hook_reinstall_ms: 0,
        last_seen_ll_keydown_seq: 0,
        pre_lock_foreground: None,
        unlock_state: UnlockState::new(),
        verify_seq: 0,
        verify_in_flight: false,
        kbd_filter_enabling: false,
        vdd_installing: false,
        vdd_driver_ready: query_mtt_vdd_status().is_installed(),
        warm_guard_timer_active: false,
        warm_guard_tick: 0,
        last_tray_tip: "",
        update_busy: false,
        dialog_open: false,
        menu_open: false,
    };

    // 启动自检：清理旧版遗留的 DWM 注册表项、恢复崩溃快照，并卸载旧版可能残留的闲置热备虚拟屏（平时保持纯物理拓扑 0 切屏）
    cleanup_legacy_dwm_mode_change_policy();
    let recovery_notice = recover_display_if_needed();
    if has_any_active_physical_monitor() {
        teardown_warm_vdd(true);
    }
    // 启动自动检测：若系统按键防护组件已安装但服务尚未启动，先自动尝试拉起一次
    if query_status() == KeyboardFilterStatus::InstalledStopped {
        let _ = try_start_service();
    }
    // 启动自检：若上次锁屏期间遭遇异常断电导致 Keyboard Filter 残留屏蔽规则，立即恢复放行
    set_system_cad_block_async(false);

    runtime.register_lock_hotkey();
    let win_l_startup_err = runtime.sync_win_l_takeover().err();
    let main_win = MainControlWindow::create(hwnd, runtime.main_window_snapshot())?;
    // 开机静默自启（--minimized）且防护已就绪时直接驻留托盘不弹窗；未就绪或手动启动则打开主界面
    if !(start_minimized && query_status().is_ready()) {
        main_win.show_and_focus();
    }
    runtime.main_window = Some(main_win);
    runtime.last_tray_tip = runtime.tray_tooltip_text();
    runtime.add_tray_icon(None);
    spawn_backdrop_prewarm(runtime.config.lock_background);
    if runtime.config.virtual_display_mode_enabled {
        runtime.schedule_warm_vdd_or_auto_install();
    }
    match recovery_notice {
        Ok(true) => runtime.show_tray_balloon(
            "已自动恢复显示配置",
            "检测到上次异常退出前的显示快照，已恢复原有物理显示器布局。",
        ),
        Err(err) => tray_error_box(hwnd, "显示拓扑自动恢复异常", &err),
        Ok(false) => {}
    }
    if let Some(err) = win_l_startup_err {
        tray_error_box(
            hwnd,
            "Win+L 锁屏接管启动失败",
            &format!("{err}\n\n已恢复 Windows 默认 Win+L 锁屏，Ctrl+Alt+L 仍可使用。"),
        );
    }

    APP.with(|slot| {
        *slot.borrow_mut() = Some(runtime);
    });

    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            windows_sys::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    let taken = APP.with(|slot| slot.borrow_mut().take());
    if let Some(mut rt) = taken {
        rt.shutdown_cleanup();
    }

    Ok(())
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    w_param: WPARAM,
    l_param: LPARAM,
) -> LRESULT {
    let taskbar_msg = TASKBAR_CREATED_MSG.load(Ordering::Acquire);
    if taskbar_msg != 0 && msg == taskbar_msg {
        APP.with(|slot| {
            if let Some(rt) = slot.borrow().as_ref() {
                rt.add_tray_icon(None);
            }
        });
        return 0;
    }
    let show_main_msg = SHOW_MAIN_MSG.load(Ordering::Acquire);
    if show_main_msg != 0 && msg == show_main_msg {
        APP.with(|slot| {
            if let Some(rt) = slot.borrow().as_ref() {
                rt.show_main_window();
            }
        });
        return 0;
    }

    match msg {
        WM_HOTKEY => {
            if w_param as i32 == LOCK_HOTKEY_ID {
                let vk = APP.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .map(|rt| rt.config.hotkey_vk)
                        .unwrap_or(0)
                });
                unsafe {
                    let _ = PostMessageW(hwnd, WM_APP_REQUEST_LOCK, vk as WPARAM, 0);
                }
            }
            0
        }
        WM_APP_REQUEST_LOCK => {
            let trigger_vk = if w_param == 0 {
                None
            } else {
                Some(w_param as u32)
            };
            let lock_err = APP.with(|slot| {
                slot.borrow_mut()
                    .as_mut()
                    .and_then(|rt| rt.enter_lock(trigger_vk).err())
            });
            if let Some((title, err)) = lock_err {
                tray_error_box(hwnd, title, &err);
            }
            0
        }
        WM_APP_UI_ACTION => {
            handle_ui_action(hwnd, w_param, l_param);
            0
        }
        WM_APP_KBD_FILTER_ENABLE_DONE => {
            handle_kbd_filter_enable_done(hwnd, l_param);
            0
        }
        WM_APP_VDD_INSTALL_DONE => {
            handle_vdd_install_done(hwnd, w_param != 0, l_param);
            0
        }
        WM_APP_VDD_WARM_SYNC => {
            if w_param != 0 {
                let should_park = APP.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .map(|rt| {
                            !rt.locked
                                && !rt.shutting_down
                                && rt.config.virtual_display_mode_enabled
                        })
                        .unwrap_or(false)
                });
                if should_park {
                    if let Err(err) = ensure_vdd_warm_parked() {
                        crate::diag::log(&format!("ensure_vdd_warm_parked FAILED: {err}"));
                    }
                    APP.with(|slot| {
                        if let Ok(mut guard) = slot.try_borrow_mut()
                            && let Some(rt) = guard.as_mut()
                        {
                            rt.vdd_driver_ready = query_mtt_vdd_status().is_installed();
                            rt.sync_warm_vdd_guard_timer();
                            rt.sync_main_window();
                        }
                    });
                }
            }
            0
        }
        WM_APP_VDD_MIGRATE_WINDOWS => {
            APP.with(|slot| {
                if let Some(rt) = slot.borrow().as_ref()
                    && rt.locked
                    && let Some(session) = rt.virtual_display_session.as_ref()
                {
                    session.migrate_windows_now();
                }
            });
            0
        }
        WM_APP_UPDATE_CHECK_DONE => {
            handle_update_check_done(hwnd, l_param);
            0
        }
        WM_APP_UPDATE_DOWNLOAD_DONE => {
            handle_update_download_done(hwnd, l_param);
            0
        }
        WM_APP_PHYS_KEY => {
            APP.with(|slot| {
                if let Some(rt) = slot.borrow_mut().as_mut() {
                    rt.handle_physical_key(w_param as u32, l_param != 0, KeySource::LowLevelHook);
                }
            });
            0
        }
        WM_INPUT => {
            if let Some((vk, is_down)) = parse_raw_keyboard_event(l_param) {
                APP.with(|slot| {
                    if let Some(rt) = slot.borrow_mut().as_mut() {
                        rt.handle_physical_key(vk, is_down, KeySource::RawInput);
                    }
                });
            }
            unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
        }
        WM_APP_PHYS_MOUSE_BLOCKED => {
            APP.with(|slot| {
                if let Some(rt) = slot.borrow_mut().as_mut() {
                    rt.handle_physical_mouse_blocked();
                }
            });
            0
        }
        WM_APP_VERIFY_RESULT => {
            APP.with(|slot| {
                if let Some(rt) = slot.borrow_mut().as_mut() {
                    rt.handle_verify_result(w_param, l_param as usize);
                }
            });
            0
        }
        WM_APP_LOCK_TICK => {
            APP.with(|slot| {
                if let Some(rt) = slot.borrow_mut().as_mut() {
                    rt.handle_lock_tick();
                }
            });
            0
        }
        WM_TIMER => {
            if w_param == WARM_VDD_GUARD_TIMER_ID {
                let rescue_tick = APP.with(|slot| {
                    if let Ok(mut guard) = slot.try_borrow_mut()
                        && let Some(rt) = guard.as_mut()
                        && !rt.locked
                        && !rt.shutting_down
                        && rt.config.virtual_display_mode_enabled
                    {
                        rt.warm_guard_tick = rt.warm_guard_tick.wrapping_add(1);
                        Some(rt.warm_guard_tick.is_multiple_of(10))
                    } else {
                        None
                    }
                });
                if let Some(rescue_windows) = rescue_tick {
                    enforce_unlocked_warm_vdd_guard(rescue_windows);
                }
            }
            0
        }
        WM_DISPLAYCHANGE => {
            unsafe {
                let _ = PostMessageW(hwnd, WM_APP_DISPLAY_CHANGE, 0, 0);
            }
            unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
        }
        WM_APP_DISPLAY_CHANGE => {
            let unlocked_vdd = APP.with(|slot| {
                let Ok(mut guard) = slot.try_borrow_mut() else {
                    return false;
                };
                let Some(rt) = guard.as_mut() else {
                    return false;
                };
                if rt.locked {
                    rt.handle_display_change();
                    false
                } else {
                    !rt.shutting_down && rt.config.virtual_display_mode_enabled
                }
            });
            if unlocked_vdd {
                refresh_warm_vdd_after_display_change();
                APP.with(|slot| {
                    if let Ok(mut guard) = slot.try_borrow_mut()
                        && let Some(rt) = guard.as_mut()
                    {
                        rt.sync_warm_vdd_guard_timer();
                    }
                });
            }
            0
        }
        WM_POWERBROADCAST => {
            if w_param == PBT_APMRESUMEAUTOMATIC as usize
                || w_param == PBT_APMRESUMESUSPEND as usize
            {
                APP.with(|slot| {
                    if let Some(rt) = slot.borrow_mut().as_mut() {
                        rt.handle_power_resume(w_param);
                    }
                });
            }
            unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) }
        }
        WM_APP_SHELL_FLYOUT_CHECK => {
            APP.with(|slot| {
                if let Some(rt) = slot.borrow_mut().as_mut() {
                    rt.handle_shell_flyout_check();
                }
            });
            0
        }
        WM_APP_TRAY_ICON => {
            let event = (l_param & 0xFFFF) as u32;
            match event {
                WM_LBUTTONDBLCLK => {
                    // 双击托盘图标打开主控界面
                    APP.with(|slot| {
                        if let Some(rt) = slot.borrow().as_ref() {
                            rt.show_main_window();
                        }
                    });
                }
                WM_RBUTTONUP => {
                    show_tray_context_menu(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_COMMAND => {
            handle_tray_menu_command(hwnd, w_param & 0xFFFF);
            0
        }
        WM_ENDSESSION => {
            let taken = APP.with(|slot| slot.borrow_mut().take());
            if let Some(mut rt) = taken {
                rt.shutdown_cleanup();
            }
            0
        }
        WM_DESTROY => {
            let taken = APP.with(|slot| slot.borrow_mut().take());
            if let Some(mut rt) = taken {
                rt.shutdown_cleanup();
            }
            unsafe {
                PostQuitMessage(0);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) },
    }
}

fn handle_ui_action(hwnd: HWND, action: usize, arg: isize) {
    match action {
        UI_ACTION_LOCK_NOW => unsafe {
            let _ = PostMessageW(hwnd, WM_APP_REQUEST_LOCK, 0, 0);
        },
        UI_ACTION_CHANGE_PASSWORD => handle_tray_menu_command(hwnd, MENU_CHANGE_PASSWORD),
        UI_ACTION_SELF_TEST => handle_tray_menu_command(hwnd, MENU_SELF_TEST),
        UI_ACTION_TOGGLE_KEEP_AWAKE => handle_tray_menu_command(hwnd, MENU_TOGGLE_KEEP_AWAKE),
        UI_ACTION_TOGGLE_CAD_BLOCK => handle_cad_block_action(hwnd),
        UI_ACTION_SELECT_BACKGROUND => {
            let idx = arg.max(0) as usize;
            let Some(&bg) = LockBackground::ALL.get(idx) else {
                return;
            };
            let save_err = APP.with(|slot| {
                if let Some(rt) = slot.borrow_mut().as_mut() {
                    if rt.config.lock_background == bg {
                        return None;
                    }
                    rt.config.lock_background = bg;
                    rt.sync_main_window();
                    spawn_backdrop_prewarm(bg);
                    if let Err(err) = save_config(&rt.config_path, &rt.config) {
                        return Some(err);
                    }
                }
                None
            });
            if let Some(err) = save_err {
                tray_error_box(hwnd, "保存背景设置失败", &err);
            }
        }
        UI_ACTION_SELECT_THEME => {
            let idx = arg.max(0) as usize;
            let Some(&theme) = AppTheme::ALL.get(idx) else {
                return;
            };
            let save_err = APP.with(|slot| {
                if let Some(rt) = slot.borrow_mut().as_mut() {
                    if rt.config.app_theme == theme && !rt.config.follow_system_theme {
                        return None;
                    }
                    rt.config.app_theme = theme;
                    // 手动点选明暗主题时若选浅色则自动关闭跟随，避免点完无反应造成困惑
                    if theme.is_light() && rt.config.follow_system_theme {
                        rt.config.follow_system_theme = false;
                    }
                    rt.sync_main_window();
                    if let Err(err) = save_config(&rt.config_path, &rt.config) {
                        return Some(err);
                    }
                }
                None
            });
            if let Some(err) = save_err {
                tray_error_box(hwnd, "保存主题设置失败", &err);
            }
        }
        UI_ACTION_TOGGLE_FOLLOW_SYSTEM_THEME => {
            let save_err = APP.with(|slot| {
                if let Some(rt) = slot.borrow_mut().as_mut() {
                    rt.config.follow_system_theme = !rt.config.follow_system_theme;
                    rt.sync_main_window();
                    if let Err(err) = save_config(&rt.config_path, &rt.config) {
                        return Some(err);
                    }
                }
                None
            });
            if let Some(err) = save_err {
                tray_error_box(hwnd, "保存主题设置失败", &err);
            }
        }
        UI_ACTION_TOGGLE_AUTOSTART => {
            let next_enable = APP.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .map(|rt| !rt.autostart_enabled)
                    .unwrap_or(false)
            });
            match set_autostart_enabled(next_enable) {
                Ok(()) => {
                    APP.with(|slot| {
                        if let Some(rt) = slot.borrow_mut().as_mut() {
                            rt.autostart_enabled = next_enable;
                            rt.sync_main_window();
                        }
                    });
                }
                Err(err) => {
                    tray_error_box(hwnd, "开机自动启动设置失败", &err);
                }
            }
        }
        UI_ACTION_TOGGLE_WIN_L_TAKEOVER => handle_toggle_win_l_takeover(hwnd),
        UI_ACTION_TOGGLE_VIRTUAL_DISPLAY_MODE => handle_toggle_virtual_display_mode(hwnd),
        UI_ACTION_CHECK_UPDATE => handle_check_update_action(hwnd),
        UI_ACTION_OPEN_REPO => {
            if let Err(err) = open_release_page(PROJECT_REPO_URL) {
                tray_error_box(hwnd, "打开项目地址失败", &err);
            }
        }
        UI_ACTION_EXIT => request_exit(hwnd),
        _ => {}
    }
}

fn handle_toggle_win_l_takeover(hwnd: HWND) {
    let outcome = APP.with(|slot| {
        let mut guard = slot.borrow_mut();
        let rt = guard.as_mut()?;
        if rt.locked || rt.dialog_open {
            return None;
        }
        let enable = !rt.config.win_l_takeover_enabled;
        if enable && !query_status().is_ready() {
            return Some((
                "请先开启系统按键防护",
                "系统按键防护尚未就绪，暂无法接管 Win+L。\n\n请先在「锁屏总览」点击「一键开启防护」并完成重启，然后再开启本开关。".to_string(),
            ));
        }
        rt.config.win_l_takeover_enabled = enable;
        if let Err(err) = rt.sync_win_l_takeover() {
            rt.config.win_l_takeover_enabled = !enable;
            let _ = rt.sync_win_l_takeover();
            return Some(("设置 Win+L 锁屏接管失败", err));
        }
        if let Err(err) = save_config(&rt.config_path, &rt.config) {
            rt.config.win_l_takeover_enabled = !enable;
            let _ = rt.sync_win_l_takeover();
            return Some(("保存 Win+L 设置失败", err));
        }
        None
    });
    if let Some((title, err)) = outcome {
        tray_error_box(hwnd, title, &err);
    }
}

fn request_exit(hwnd: HWND) {
    let busy_reason = APP.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(AppRuntime::background_install_busy_reason)
    });
    if let Some(msg) = busy_reason {
        tray_info_box(hwnd, "后台任务进行中", msg);
        return;
    }
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

fn handle_toggle_virtual_display_mode(hwnd: HWND) {
    let state = APP.with(|slot| {
        let guard = slot.borrow();
        let rt = guard.as_ref()?;
        if rt.locked || rt.dialog_open || rt.vdd_installing {
            return None;
        }
        Some(rt.config.virtual_display_mode_enabled)
    });
    let Some(currently_enabled) = state else {
        return;
    };

    if currently_enabled {
        let save_err = APP.with(|slot| {
            if let Some(rt) = slot.borrow_mut().as_mut() {
                rt.config.virtual_display_mode_enabled = false;
                rt.set_warm_guard_timer(false);
                rt.sync_main_window();
                return save_config(&rt.config_path, &rt.config).err();
            }
            None
        });
        cleanup_legacy_dwm_mode_change_policy();
        teardown_warm_vdd(false);
        if let Some(err) = save_err {
            tray_error_box(hwnd, "保存虚拟屏模式设置失败", &err);
        }
        return;
    }

    let installed = query_mtt_vdd_status().is_installed();
    APP.with(|slot| {
        if let Some(rt) = slot.borrow_mut().as_mut() {
            rt.vdd_driver_ready = installed;
        }
    });
    if installed {
        cleanup_legacy_dwm_mode_change_policy();
        let save_err = APP.with(|slot| {
            if let Some(rt) = slot.borrow_mut().as_mut() {
                rt.config.virtual_display_mode_enabled = true;
                rt.schedule_warm_vdd_or_auto_install();
                rt.sync_main_window();
                return save_config(&rt.config_path, &rt.config).err();
            }
            None
        });
        if let Some(err) = save_err {
            tray_error_box(hwnd, "保存虚拟屏模式设置失败", &err);
        } else {
            tray_info_box(
                hwnd,
                "已开启虚拟屏扩展模式",
                "MttVDD 虚拟屏驱动已就绪：\n· 物理显示器点亮时：采用 UIAccess 超级置顶层零切屏覆盖物理屏（开始菜单与通知中心零泄露、零黑屏、零收缩，解锁瞬间原样呈现）；\n· 物理显示器断电/无头连接时：自动挂载 MttVDD 虚拟显示器供远程桌面与 AI CUA 持续工作。",
            );
        }
        return;
    }

    let confirmed = tray_confirm_box(
        hwnd,
        "安装虚拟显示器驱动（MttVDD）",
        &format!(
            "虚拟屏扩展模式依赖开源 MIT 驱动 VirtualDrivers/Virtual-Display-Driver（v{MTT_VDD_VERSION}）。\n\n\
             确认后将执行以下操作：\n\
             · 从 GitHub 下载官方驱动包与 NefCon 安装工具，并严格校验固定 SHA-256\n\
             · 将驱动自带的 SignPath 签名证书导入本机受信任发布者（TrustedPublisher）\n\
             · 注册 Root\\MttVDD 虚拟显示器设备（不改动向日葵 / GameViewer 等现有驱动）\n\n\
             完成后可随时在安全设置中关闭该模式，或在设备管理器卸载该驱动。"
        ),
        "下载并安装",
        "暂不安装",
        false,
    );
    if !confirmed {
        return;
    }

    APP.with(|slot| {
        if let Some(rt) = slot.borrow_mut().as_mut() {
            rt.vdd_installing = true;
            rt.sync_main_window();
        }
    });
    spawn_vdd_driver_install(hwnd, false);
}

fn handle_vdd_install_done(hwnd: HWND, silent_auto: bool, l_param: LPARAM) {
    if l_param == 0 {
        return;
    }
    let res = unsafe { *Box::from_raw(l_param as *mut Result<(), String>) };
    cleanup_legacy_dwm_mode_change_policy();
    let save_err = APP.with(|slot| {
        if let Some(rt) = slot.borrow_mut().as_mut() {
            rt.vdd_installing = false;
            rt.vdd_driver_ready = res.is_ok() || query_mtt_vdd_status().is_installed();
            if res.is_ok() {
                rt.config.virtual_display_mode_enabled = true;
                let err = save_config(&rt.config_path, &rt.config).err();
                rt.schedule_warm_vdd_or_auto_install();
                rt.sync_main_window();
                return err;
            }
            rt.sync_main_window();
        }
        None
    });
    match res {
        Ok(()) => {
            if let Some(err) = save_err {
                if !silent_auto {
                    tray_error_box(hwnd, "驱动已安装但保存配置失败", &err);
                } else {
                    crate::diag::log(&format!("silent vdd install save_config FAILED: {err}"));
                }
            } else if silent_auto {
                APP.with(|slot| {
                    if let Some(rt) = slot.borrow().as_ref() {
                        rt.show_tray_balloon(
                            "虚拟显示器驱动已自动就绪",
                            "MttVDD 驱动部署完成（有物理屏时走零切屏超级置顶防窥，无头时自动启用虚拟屏）；如不使用可在安全设置中关闭。",
                        );
                    }
                });
            } else {
                tray_info_box(
                    hwnd,
                    "虚拟显示器驱动安装完成",
                    "MttVDD 虚拟显示器驱动已就绪，并已自动开启「虚拟屏扩展模式」。\n\n有物理显示器时全程零切屏（零黑屏、零收缩、解锁原样直出）；无头断电时自动启用虚拟屏兜底。",
                );
            }
        }
        Err(err) => {
            crate::diag::log(&format!(
                "vdd_install_done FAILED silent_auto={silent_auto}: {err}"
            ));
            if silent_auto {
                APP.with(|slot| {
                    if let Some(rt) = slot.borrow().as_ref() {
                        rt.show_tray_balloon(
                            "虚拟屏驱动后台安装未完成",
                            "可在联网后于 VeilLock 安全设置中重新点击「虚拟屏扩展模式」完成驱动安装。",
                        );
                    }
                });
            } else {
                tray_error_box(hwnd, "安装 MttVDD 驱动失败", &err);
            }
        }
    }
}

fn handle_cad_block_action(hwnd: HWND) {
    let busy = APP.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|rt| rt.kbd_filter_enabling || rt.dialog_open)
            .unwrap_or(true)
    });
    if busy {
        return;
    }

    match query_status() {
        KeyboardFilterStatus::Running => {
            APP.with(|slot| {
                if let Some(rt) = slot.borrow_mut().as_mut() {
                    rt.register_lock_hotkey();
                    let _ = rt.sync_win_l_takeover();
                    rt.sync_main_window();
                }
            });
        }
        KeyboardFilterStatus::InstalledStopped => {
            if try_start_service() {
                APP.with(|slot| {
                    if let Some(rt) = slot.borrow_mut().as_mut() {
                        rt.register_lock_hotkey();
                        let _ = rt.sync_win_l_takeover();
                        rt.sync_main_window();
                    }
                });
                tray_info_box(
                    hwnd,
                    "系统防护已就绪",
                    "系统按键防护服务已自动启动，现在即可开始使用 VeilLock 隐私锁屏。",
                );
            } else {
                prompt_restart_now(hwnd);
            }
        }
        KeyboardFilterStatus::NotInstalled => {
            let confirmed = tray_confirm_box(
                hwnd,
                "开启系统按键防护",
                "首次使用需要开启 Windows 官方按键防护组件，防止锁屏时通过系统快捷键退出。\n\n\
                 · 仅需配置一次，不影响后台程序与远程操控\n\
                 · 配置过程在后台运行（约 10~40 秒）\n\
                 · 完成后会自动提醒你重启电脑生效",
                "立即开启",
                "暂不开启",
                false,
            );
            if !confirmed {
                return;
            }
            APP.with(|slot| {
                if let Some(rt) = slot.borrow_mut().as_mut() {
                    rt.kbd_filter_enabling = true;
                    rt.sync_main_window();
                }
            });
            let hwnd_raw = hwnd as isize;
            let _ = std::thread::Builder::new()
                .name("veillock-kbdfilter-install".to_string())
                .spawn(move || {
                    let res = enable_windows_keyboard_filter_feature();
                    let boxed_ptr = Box::into_raw(Box::new(res));
                    let posted = unsafe {
                        PostMessageW(
                            hwnd_raw as HWND,
                            WM_APP_KBD_FILTER_ENABLE_DONE,
                            0,
                            boxed_ptr as LPARAM,
                        )
                    };
                    if posted == 0 {
                        unsafe {
                            drop(Box::from_raw(boxed_ptr));
                        }
                    }
                });
        }
    }
}

fn handle_kbd_filter_enable_done(hwnd: HWND, l_param: LPARAM) {
    if l_param == 0 {
        return;
    }
    let res = unsafe { *Box::from_raw(l_param as *mut Result<EnableFeatureOutcome, String>) };
    APP.with(|slot| {
        if let Some(rt) = slot.borrow_mut().as_mut() {
            rt.kbd_filter_enabling = false;
            if query_status().is_ready() {
                rt.register_lock_hotkey();
                let _ = rt.sync_win_l_takeover();
            }
            rt.sync_main_window();
            rt.show_main_window();
        }
    });
    match res {
        Ok(EnableFeatureOutcome::ReadyNow) => tray_info_box(
            hwnd,
            "系统防护已就绪",
            "系统按键防护已开启并立即生效，无需重启电脑，现在即可使用 VeilLock 隐私锁屏。",
        ),
        Ok(EnableFeatureOutcome::RestartRequired) => {
            prompt_restart_now(hwnd);
        }
        Err(err) => tray_error_box(
            hwnd,
            "开启失败",
            &format!(
                "{err}\n\n注：该防护组件仅 Windows 企业版/教育版支持，也可手动在管理员 PowerShell 运行：\nEnable-WindowsOptionalFeature -Online -FeatureName Client-DeviceLockdown, Client-KeyboardFilter -All -NoRestart"
            ),
        ),
    }
}

fn handle_check_update_action(hwnd: HWND) {
    let busy_reason = APP.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(AppRuntime::background_install_busy_reason)
    });
    if let Some(msg) = busy_reason {
        tray_info_box(hwnd, "后台任务进行中", msg);
        return;
    }
    let can_start = APP.with(|slot| {
        if let Some(rt) = slot.borrow_mut().as_mut() {
            if rt.locked || rt.dialog_open || rt.update_busy {
                return false;
            }
            rt.update_busy = true;
            rt.sync_main_window();
            return true;
        }
        false
    });
    if !can_start {
        return;
    }

    let hwnd_raw = hwnd as isize;
    let _ = std::thread::Builder::new()
        .name("veillock-update-check".to_string())
        .spawn(move || {
            let res = check_latest_release();
            let boxed_ptr = Box::into_raw(Box::new(res));
            let posted = unsafe {
                PostMessageW(
                    hwnd_raw as HWND,
                    WM_APP_UPDATE_CHECK_DONE,
                    0,
                    boxed_ptr as LPARAM,
                )
            };
            if posted == 0 {
                unsafe {
                    drop(Box::from_raw(boxed_ptr));
                }
            }
        });
}

fn handle_update_check_done(hwnd: HWND, l_param: LPARAM) {
    if l_param == 0 {
        return;
    }
    let res = unsafe { *Box::from_raw(l_param as *mut Result<UpdateCheckOutcome, String>) };
    APP.with(|slot| {
        if let Some(rt) = slot.borrow_mut().as_mut() {
            rt.update_busy = false;
            rt.sync_main_window();
        }
    });

    match res {
        Ok(UpdateCheckOutcome::NoReleaseYet { current_version }) => tray_info_box(
            hwnd,
            "检查更新",
            &format!(
                "当前版本为 v{current_version}。\n\nGitHub 仓库暂未发布正式 Release 版本，待发布后可在此一键检查与升级。"
            ),
        ),
        Ok(UpdateCheckOutcome::UpToDate {
            current_version,
            latest_tag,
        }) => tray_info_box(
            hwnd,
            "当前已是最新版本",
            &format!("当前安装的 VeilLock v{current_version} 已是最新正式版本（{latest_tag}）。"),
        ),
        Ok(UpdateCheckOutcome::UpdateAvailable {
            current_version,
            release,
        }) => {
            let notes = summarize_release_notes(&release.body);
            if release.installer_url.is_some() {
                let confirmed = tray_confirm_box(
                    hwnd,
                    &format!("发现新版本 {}", release.tag_name),
                    &format!(
                        "当前版本：v{current_version}\n最新版本：{}\n\n更新说明：\n{notes}\n\n点击「立即下载并升级」将自动下载官方安装包、校验完整性并保留密码配置无缝覆盖升级。",
                        release.tag_name
                    ),
                    "立即下载并升级",
                    "暂不升级",
                    false,
                );
                if confirmed {
                    start_update_download(hwnd, release);
                }
            } else {
                let open_now = tray_confirm_box(
                    hwnd,
                    &format!("发现新版本 {}", release.tag_name),
                    &format!(
                        "当前版本：v{current_version}\n最新版本：{}\n\n更新说明：\n{notes}\n\n该版本未附带一键安装包，是否打开 GitHub Release 页面手动下载？",
                        release.tag_name
                    ),
                    "打开发布页",
                    "稍后",
                    false,
                );
                if open_now && let Err(err) = open_release_page(&release.html_url) {
                    tray_error_box(hwnd, "打开发布页失败", &err);
                }
            }
        }
        Err(err) => tray_error_box(
            hwnd,
            "检查更新失败",
            &format!("{err}\n\n你也可以手动访问发布页面查看：\n{RELEASES_PAGE_URL}"),
        ),
    }
}

fn start_update_download(hwnd: HWND, release: crate::updater::ReleaseInfo) {
    let can_start = APP.with(|slot| {
        if let Some(rt) = slot.borrow_mut().as_mut() {
            if rt.locked || rt.update_busy {
                return false;
            }
            rt.update_busy = true;
            rt.sync_main_window();
            rt.show_tray_balloon(
                "正在下载更新",
                &format!("正在后台下载 VeilLock {} 安装包...", release.tag_name),
            );
            return true;
        }
        false
    });
    if !can_start {
        return;
    }

    let hwnd_raw = hwnd as isize;
    let _ = std::thread::Builder::new()
        .name("veillock-update-download".to_string())
        .spawn(move || {
            let res = download_release_installer(&release);
            let boxed_ptr = Box::into_raw(Box::new(res));
            let posted = unsafe {
                PostMessageW(
                    hwnd_raw as HWND,
                    WM_APP_UPDATE_DOWNLOAD_DONE,
                    0,
                    boxed_ptr as LPARAM,
                )
            };
            if posted == 0 {
                unsafe {
                    drop(Box::from_raw(boxed_ptr));
                }
            }
        });
}

fn handle_update_download_done(hwnd: HWND, l_param: LPARAM) {
    if l_param == 0 {
        return;
    }
    let res = unsafe { *Box::from_raw(l_param as *mut Result<DownloadedInstaller, String>) };
    APP.with(|slot| {
        if let Some(rt) = slot.borrow_mut().as_mut() {
            rt.update_busy = false;
            rt.sync_main_window();
        }
    });

    match res {
        Ok(downloaded) => {
            let verify_tip = if downloaded.sha256_verified {
                "SHA-256 完整性校验已通过。"
            } else {
                "安装包已下载就绪。"
            };
            let proceed = tray_confirm_box(
                hwnd,
                &format!("VeilLock {} 已下载完成", downloaded.tag_name),
                &format!(
                    "{verify_tip}\n\n即将启动安装程序覆盖升级，当前 VeilLock 将先自动退出，升级完成后会自动重新启动并保留所有密码与设置。"
                ),
                "立即安装升级",
                "稍后手动安装",
                false,
            );
            if proceed {
                let busy_reason = APP.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .and_then(AppRuntime::background_install_busy_reason)
                });
                if let Some(msg) = busy_reason {
                    tray_info_box(
                        hwnd,
                        "后台任务进行中",
                        &format!(
                            "{msg}\n\n更新安装包已下载保存在：\n{}",
                            downloaded.file_path.display()
                        ),
                    );
                    return;
                }
                match launch_installer_for_upgrade(&downloaded.file_path) {
                    Ok(()) => unsafe {
                        let _ = DestroyWindow(hwnd);
                    },
                    Err(err) => tray_error_box(
                        hwnd,
                        "启动升级程序失败",
                        &format!(
                            "{err}\n\n安装包已保存在：\n{}",
                            downloaded.file_path.display()
                        ),
                    ),
                }
            }
        }
        Err(err) => tray_error_box(
            hwnd,
            "下载更新失败",
            &format!("{err}\n\n你也可以前往发布页面手动下载：\n{RELEASES_PAGE_URL}"),
        ),
    }
}

fn prompt_restart_now(hwnd: HWND) {
    let restart_now = tray_confirm_box(
        hwnd,
        "系统防护已开启 · 需要重启电脑",
        "系统按键防护已配置完成，需要重启一次电脑才能加载生效。\n\n\
         请先保存当前未保存的工作；选择「稍后重启」可在方便时自行重启电脑。",
        "立即重启",
        "稍后重启",
        true,
    );
    if restart_now {
        if let Err(err) = request_system_restart() {
            tray_error_box(
                hwnd,
                "发起重启失败",
                &format!("{err}\n\n请手动通过 Windows 开始菜单重启电脑即可生效。"),
            );
        }
    } else {
        APP.with(|slot| {
            if let Some(rt) = slot.borrow().as_ref() {
                rt.show_tray_balloon(
                    "请记得重启电脑",
                    "重启完成后打开 VeilLock 即可使用隐私锁屏。",
                );
            }
        });
    }
}

fn show_tray_context_menu(hwnd: HWND) {
    let can_open = APP.with(|slot| {
        let mut guard = slot.borrow_mut();
        let rt = guard.as_mut()?;
        if rt.locked || rt.dialog_open || rt.menu_open {
            return None;
        }
        rt.menu_open = true;
        Some((
            rt.config.keep_awake_while_locked,
            rt.is_win_l_takeover_active(),
        ))
    });
    let Some((keep_awake, win_l_active)) = can_open else {
        return;
    };

    let elevated = is_elevated();
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            APP.with(|slot| {
                if let Some(rt) = slot.borrow_mut().as_mut() {
                    rt.menu_open = false;
                }
            });
            return;
        }

        append_menu_item(menu, MF_STRING | MF_DEFAULT, MENU_OPEN_MAIN, "打开主界面");
        if query_status().is_ready() {
            let lock_label = if win_l_active {
                "立即隐私锁定 (Win+L / Ctrl+Alt+L)"
            } else {
                "立即隐私锁定 (Ctrl+Alt+L)"
            };
            append_menu_item(menu, MF_STRING, MENU_LOCK_NOW, lock_label);
        } else {
            append_menu_item(
                menu,
                MF_STRING | MF_GRAYED,
                MENU_LOCK_NOW,
                "立即隐私锁定（待开启系统防护）",
            );
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, null());

        append_menu_item(menu, MF_STRING, MENU_CHANGE_PASSWORD, "修改解锁密码...");
        append_menu_item(menu, MF_STRING, MENU_SELF_TEST, "运行环境自检");
        append_menu_item(menu, MF_STRING, MENU_CHECK_UPDATE, "检查更新...");
        let awake_flag = MF_STRING | if keep_awake { MF_CHECKED } else { MF_UNCHECKED };
        append_menu_item(
            menu,
            awake_flag,
            MENU_TOGGLE_KEEP_AWAKE,
            "锁屏时保持屏幕唤醒",
        );

        if elevated {
            append_menu_item(
                menu,
                MF_STRING | MF_GRAYED,
                MENU_RELAUNCH_ADMIN,
                "当前已为管理员权限",
            );
        } else {
            append_menu_item(menu, MF_STRING, MENU_RELAUNCH_ADMIN, "以管理员权限重启");
        }

        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        append_menu_item(menu, MF_STRING, MENU_EXIT, "退出");

        let mut pt = POINT { x: 0, y: 0 };
        let _ = GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            0,
            hwnd,
            null(),
        );
        let _ = DestroyMenu(menu);
    }

    APP.with(|slot| {
        if let Some(rt) = slot.borrow_mut().as_mut() {
            rt.menu_open = false;
        }
    });
}

fn handle_tray_menu_command(hwnd: HWND, cmd: usize) {
    match cmd {
        MENU_OPEN_MAIN => {
            APP.with(|slot| {
                if let Some(rt) = slot.borrow().as_ref() {
                    rt.show_main_window();
                }
            });
        }
        MENU_LOCK_NOW => unsafe {
            let _ = PostMessageW(hwnd, WM_APP_REQUEST_LOCK, 0, 0);
        },
        MENU_SELF_TEST => {
            let _guard = DialogOpenGuard::enter();
            match run_live_capture_and_clickthrough_self_test() {
                Ok(report) => tray_info_box(hwnd, "运行环境自检结果", &report.summary_text()),
                Err(err) => tray_error_box(hwnd, "运行环境自检失败", &err),
            }
        }
        MENU_TOGGLE_KEEP_AWAKE => {
            let save_err = APP.with(|slot| {
                if let Some(rt) = slot.borrow_mut().as_mut() {
                    rt.config.keep_awake_while_locked = !rt.config.keep_awake_while_locked;
                    rt.sync_main_window();
                    if let Err(err) = save_config(&rt.config_path, &rt.config) {
                        return Some(err);
                    }
                }
                None
            });
            if let Some(err) = save_err {
                tray_error_box(hwnd, "保存配置失败", &err);
            }
        }
        MENU_CHANGE_PASSWORD => {
            let existing = APP.with(|slot| {
                let mut guard = slot.borrow_mut();
                let rt = guard.as_mut()?;
                if rt.locked || rt.dialog_open {
                    return None;
                }
                rt.dialog_open = true;
                Some(rt.config.clone())
            });
            let Some(cfg_snapshot) = existing else {
                return;
            };
            let effective_theme =
                resolve_effective_theme(cfg_snapshot.app_theme, cfg_snapshot.follow_system_theme);
            let dlg_res = prompt_change_password(&cfg_snapshot, effective_theme);
            let modal_err = APP.with(|slot| {
                if let Some(rt) = slot.borrow_mut().as_mut() {
                    rt.dialog_open = false;
                    match dlg_res {
                        Ok(Some(mut new_pwd)) => {
                            let update_res = rt
                                .config
                                .update_password(&new_pwd)
                                .and_then(|_| save_config(&rt.config_path, &rt.config));
                            unsafe {
                                crate::crypto::zeroize_bytes(new_pwd.as_bytes_mut());
                            }
                            match update_res {
                                Ok(()) => {
                                    rt.show_tray_balloon("密码已更新", "新解锁密码已加密保存。");
                                }
                                Err(err) => return Some(("更新密码失败", err)),
                            }
                        }
                        Ok(None) => {}
                        Err(err) => return Some(("打开改密窗口失败", err)),
                    }
                }
                None
            });
            if let Some((title, err)) = modal_err {
                tray_error_box(hwnd, title, &err);
            }
        }
        MENU_CHECK_UPDATE => {
            handle_check_update_action(hwnd);
        }
        MENU_RELAUNCH_ADMIN => {
            let busy_reason = APP.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .and_then(AppRuntime::background_install_busy_reason)
            });
            if let Some(msg) = busy_reason {
                tray_info_box(hwnd, "后台任务进行中", msg);
                return;
            }
            if let Err(err) = relaunch_as_admin() {
                tray_error_box(hwnd, "提权重启失败", &err);
                return;
            }
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
        MENU_EXIT => request_exit(hwnd),
        _ => {}
    }
}

unsafe fn append_menu_item(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    flags: u32,
    id: usize,
    text: &str,
) {
    let w = to_wide(text);
    unsafe {
        AppendMenuW(menu, flags, id, w.as_ptr());
    }
}

fn build_tray_nid(hwnd: HWND) -> NOTIFYICONDATAW {
    let icon = load_app_icon(16, 16);
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uCallbackMessage = WM_APP_TRAY_ICON;
    nid.hIcon = icon;
    nid
}

fn copy_wide_trunc(dst: &mut [u16], text: &str) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let wide = to_wide(text);
    let max_copy = dst.len() - 1;
    let count = wide.len().saturating_sub(1).min(max_copy);
    dst[..count].copy_from_slice(&wide[..count]);
    dst[count] = 0;
}

fn resolve_dialog_owner(main_hwnd: Option<HWND>, tray_hwnd: HWND) -> HWND {
    if let Some(h) = main_hwnd
        && !h.is_null()
        && unsafe { IsWindowVisible(h) } != 0
    {
        return h;
    }
    tray_hwnd
}

/// 弹窗必须归属到当前可见主窗口，否则传隐藏托盘窗口会导致弹窗失去模态、掉到主窗口后方并让 `dialog_open` 卡死。
fn dialog_owner_hwnd(tray_hwnd: HWND) -> HWND {
    let main_hwnd = APP.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|rt| rt.main_window.as_ref())
            .map(|win| win.hwnd())
    });
    resolve_dialog_owner(main_hwnd, tray_hwnd)
}

struct DialogOpenGuard {
    prev: bool,
}

impl DialogOpenGuard {
    fn enter() -> Self {
        let prev = APP.with(|slot| {
            if let Some(rt) = slot.borrow_mut().as_mut() {
                let p = rt.dialog_open;
                rt.dialog_open = true;
                p
            } else {
                false
            }
        });
        Self { prev }
    }
}

impl Drop for DialogOpenGuard {
    fn drop(&mut self) {
        APP.with(|slot| {
            if let Some(rt) = slot.borrow_mut().as_mut() {
                rt.dialog_open = self.prev;
            }
        });
    }
}

fn tray_info_box(tray_hwnd: HWND, title: &str, text: &str) {
    let _guard = DialogOpenGuard::enter();
    show_info_box(dialog_owner_hwnd(tray_hwnd), title, text);
}

fn tray_error_box(tray_hwnd: HWND, title: &str, text: &str) {
    let _guard = DialogOpenGuard::enter();
    show_error_box(dialog_owner_hwnd(tray_hwnd), title, text);
}

fn tray_confirm_box(
    tray_hwnd: HWND,
    title: &str,
    text: &str,
    primary_label: &str,
    secondary_label: &str,
    topmost: bool,
) -> bool {
    let _guard = DialogOpenGuard::enter();
    show_confirm_box_with_labels(
        dialog_owner_hwnd(tray_hwnd),
        title,
        text,
        primary_label,
        secondary_label,
        topmost,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_lock_and_exit_lock_do_not_panic() {
        let _serial = crate::input_hook::TEST_HOOK_SERIAL_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::win_util::enable_dpi_awareness();
        let hinstance = unsafe { GetModuleHandleW(null()) };
        let class_name = to_wide("PrivacyCuaLock_TestTrayHost");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(tray_wnd_proc),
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
        unsafe {
            RegisterClassExW(&wc);
        }
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                hinstance,
                null(),
            )
        };
        assert!(!hwnd.is_null());

        let mut cfg = AppConfig::from_new_password("Test1234").unwrap();
        cfg.block_cad_on_lock = false;
        cfg.virtual_display_mode_enabled = false;
        let mut rt = AppRuntime {
            hwnd,
            config_path: PathBuf::from("temp_unused.txt"),
            config: cfg,
            autostart_enabled: false,
            hotkey_registered: false,
            win_l_policy_active: false,
            win_l_hook: None,
            shutting_down: false,
            locked: false,
            main_window: None,
            virtual_display_session: None,
            overlay: None,
            hook: None,
            raw_keyboard: None,
            flyout_guard: None,
            fg_lock_guard: None,
            flyout_dismiss_state: FlyoutDismissState::default(),
            last_hook_reinstall_ms: 0,
            last_seen_ll_keydown_seq: 0,
            pre_lock_foreground: None,
            unlock_state: UnlockState::new(),
            verify_seq: 0,
            verify_in_flight: false,
            kbd_filter_enabling: false,
            vdd_installing: false,
            vdd_driver_ready: false,
            warm_guard_timer_active: false,
            warm_guard_tick: 0,
            last_tray_tip: "",
            update_busy: false,
            dialog_open: false,
            menu_open: false,
        };
        let main_win = MainControlWindow::create(hwnd, rt.main_window_snapshot()).unwrap();
        main_win.show_and_focus();

        // 隐藏托盘窗口作为 fallback；可见主窗口时优先归属主窗口，防止模态弹窗掉到主窗口后方
        assert_eq!(resolve_dialog_owner(None, hwnd), hwnd);
        assert_eq!(
            resolve_dialog_owner(Some(main_win.hwnd()), hwnd),
            main_win.hwnd()
        );
        main_win.hide();
        assert_eq!(resolve_dialog_owner(Some(main_win.hwnd()), hwnd), hwnd);
        main_win.show_and_focus();
        rt.main_window = Some(main_win);

        APP.with(|slot| {
            *slot.borrow_mut() = Some(rt);
        });

        let blocked_res = APP.with(|slot| {
            slot.borrow_mut()
                .as_mut()
                .unwrap()
                .enter_lock_with_protection_ready(None, false)
        });
        assert!(
            blocked_res.is_err(),
            "未就绪时必须拒绝进入锁屏，但返回了 Ok"
        );

        let lock_res = APP.with(|slot| {
            slot.borrow_mut()
                .as_mut()
                .unwrap()
                .enter_lock_with_protection_ready(None, true)
        });
        assert!(lock_res.is_ok(), "enter_lock failed: {lock_res:?}");
        assert!(APP.with(|slot| slot.borrow().as_ref().unwrap().flyout_guard.is_some()));

        let taken = APP.with(|slot| slot.borrow_mut().take());
        if let Some(mut rt) = taken {
            rt.exit_lock();
            assert!(rt.flyout_guard.is_none());
            rt.main_window = None;
        }
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}
