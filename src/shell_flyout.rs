//! Windows 系统弹层监测与自动收起模块：
//! - Windows 11 的开始菜单（band=6）、搜索（band=6）、跳转列表（band=6）、日历/通知中心与快捷设置（band=4）、
//!   Alt+Tab 任务切换（band=16）位于比普通 ZBID_DESKTOP（band=1）更高的窗口层级，
//!   普通 `SetWindowPos(HWND_TOPMOST)` 无法跨层盖住它们。
//! - 本模块通过 `FindWindowExW`（`EnumWindows` 会漏掉高 band UWP 窗口）结合 `DWMWA_CLOAKED` 精准识别
//!   已实际显示的系统弹层，在锁屏进入及锁屏期间先以 `SetForegroundWindow(GetShellWindow())` 触发原生
//!   light-dismiss；仅当弹层仍未收起且确认前台窗口属于该弹层进程时才补发注入 `VK_ESCAPE`，绝不误伤普通应用，
//!   也绝不隐藏或终止系统宿主进程。

use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, HWND, RECT};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND, FindWindowExW,
    GetClassNameW, GetForegroundWindow, GetShellWindow, GetWindowRect, GetWindowThreadProcessId,
    IsWindowVisible, PostMessageW, SetForegroundWindow, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS,
};

use crate::display_session::force_restore_foreground_window;
use crate::input_hook::{VEILLOCK_SYNTH_EXTRA_INFO, current_monotonic_ms};
use crate::messages::WM_APP_SHELL_FLYOUT_CHECK;

const OBJID_WINDOW: i32 = 0;
const CHILDID_SELF: i32 = 0;
const VK_ESCAPE: u16 = 0x1B;
const MIN_FLYOUT_SIZE_PX: i32 = 5;
const DISMISS_COOLDOWN_MS: u64 = 120;
const LOCK_ENTRY_SETTLE_DELAY: Duration = Duration::from_millis(35);

static FLYOUT_CHECK_PENDING: AtomicBool = AtomicBool::new(false);
static FLYOUT_EVENT_TARGET_HWND: AtomicIsize = AtomicIsize::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OpenFlyout {
    pid: u32,
}

/// 单步收起策略决策（便于纯单元测试验证冷却与防误发 `Esc` 逻辑）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DismissAction {
    None,
    FocusShellWindow,
    SendEscapeToForegroundFlyout,
}

/// 锁屏期间系统弹层收起状态机。
#[derive(Clone, Debug, Default)]
pub struct FlyoutDismissState {
    last_action_ms: u64,
    consecutive_attempts: u8,
}

impl FlyoutDismissState {
    pub fn decide(
        &mut self,
        has_open: bool,
        fg_is_open_flyout: bool,
        now_ms: u64,
    ) -> DismissAction {
        if !has_open {
            self.last_action_ms = 0;
            self.consecutive_attempts = 0;
            return DismissAction::None;
        }
        if self.last_action_ms != 0
            && now_ms.saturating_sub(self.last_action_ms) < DISMISS_COOLDOWN_MS
        {
            return DismissAction::None;
        }
        let action = if self.consecutive_attempts == 0 || !fg_is_open_flyout {
            DismissAction::FocusShellWindow
        } else {
            DismissAction::SendEscapeToForegroundFlyout
        };
        self.last_action_ms = now_ms;
        self.consecutive_attempts = self.consecutive_attempts.saturating_add(1);
        action
    }
}

/// 通过 `WinEvent` 实时监听前台切换、窗口显示与 DWM 解除遮蔽事件（同线程 `WINEVENT_OUTOFCONTEXT`）。
pub struct ShellFlyoutGuard {
    hooks: Vec<HWINEVENTHOOK>,
}

impl ShellFlyoutGuard {
    pub fn install(target_hwnd: HWND) -> Result<Self, String> {
        if target_hwnd.is_null() {
            return Err("无法在空窗口句柄上安装系统弹层监听".to_string());
        }
        FLYOUT_EVENT_TARGET_HWND.store(target_hwnd as isize, Ordering::Release);
        FLYOUT_CHECK_PENDING.store(false, Ordering::Release);

        let events = [
            EVENT_SYSTEM_FOREGROUND,
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_UNCLOAKED,
        ];
        let mut hooks = Vec::with_capacity(events.len());
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        for ev in events {
            let hook =
                unsafe { SetWinEventHook(ev, ev, null_mut(), Some(win_event_proc), 0, 0, flags) };
            if hook.is_null() {
                for h in hooks {
                    unsafe {
                        let _ = UnhookWinEvent(h);
                    }
                }
                FLYOUT_EVENT_TARGET_HWND.store(0, Ordering::Release);
                FLYOUT_CHECK_PENDING.store(false, Ordering::Release);
                return Err(format!("安装系统弹层 WinEvent 监听失败（event=0x{ev:X}）"));
            }
            hooks.push(hook);
        }

        Ok(Self { hooks })
    }
}

impl Drop for ShellFlyoutGuard {
    fn drop(&mut self) {
        FLYOUT_EVENT_TARGET_HWND.store(0, Ordering::Release);
        FLYOUT_CHECK_PENDING.store(false, Ordering::Release);
        for hook in self.hooks.drain(..) {
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
    }
}

/// 合并投递一次系统弹层检查消息，避免突发 WinEvent 塞满宿主消息队列。
pub fn request_flyout_check(target_hwnd: HWND) {
    if target_hwnd.is_null() {
        return;
    }
    if FLYOUT_CHECK_PENDING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        unsafe {
            let _ = PostMessageW(target_hwnd, WM_APP_SHELL_FLYOUT_CHECK, 0, 0);
        }
    }
}

/// 在真正开始处理 `WM_APP_SHELL_FLYOUT_CHECK` 前清除合并标记，确保处理期间的新事件仍会再次触发。
pub fn clear_pending_flyout_check() {
    FLYOUT_CHECK_PENDING.store(false, Ordering::Release);
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if hwnd.is_null() || id_object != OBJID_WINDOW || id_child != CHILDID_SELF {
        return;
    }
    let target = FLYOUT_EVENT_TARGET_HWND.load(Ordering::Acquire) as HWND;
    if !target.is_null() {
        request_flyout_check(target);
    }
}

/// 仅凭窗口类名做第一轮快速初筛，避免对普通应用窗口打开进程句柄。
fn is_candidate_flyout_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Windows.UI.Core.CoreWindow"
            | "Xaml_WindowedPopupClass"
            | "ControlCenterWindow"
            | "XamlExplorerHostIslandWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "MultitaskingViewFrame"
    )
}

/// 精准判断窗口是否属于可能压在锁屏遮罩上方或抢占视觉焦点的 Windows 系统弹层。
pub fn is_shell_flyout_window(
    proc_exe: &str,
    class_name: &str,
    visible: bool,
    cloaked: bool,
    width: i32,
    height: i32,
) -> bool {
    if !visible || cloaked || width < MIN_FLYOUT_SIZE_PX || height < MIN_FLYOUT_SIZE_PX {
        return false;
    }
    if proc_exe.eq_ignore_ascii_case("startmenuexperiencehost.exe")
        || proc_exe.eq_ignore_ascii_case("shellexperiencehost.exe")
        || proc_exe.eq_ignore_ascii_case("searchhost.exe")
        || proc_exe.eq_ignore_ascii_case("searchapp.exe")
    {
        return matches!(
            class_name,
            "Windows.UI.Core.CoreWindow" | "Xaml_WindowedPopupClass"
        );
    }
    if proc_exe.eq_ignore_ascii_case("shellhost.exe") {
        return matches!(
            class_name,
            "ControlCenterWindow" | "Windows.UI.Core.CoreWindow"
        );
    }
    if proc_exe.eq_ignore_ascii_case("explorer.exe") {
        return matches!(
            class_name,
            "XamlExplorerHostIslandWindow"
                | "TopLevelWindowForOverflowXamlIsland"
                | "MultitaskingViewFrame"
        );
    }
    false
}

fn find_open_shell_flyouts() -> Vec<OpenFlyout> {
    let self_pid = std::process::id();
    let mut found = Vec::new();
    let mut cur = null_mut();
    let mut class_buf = [0u16; 128];

    loop {
        cur = unsafe { FindWindowExW(null_mut(), cur, null(), null()) };
        if cur.is_null() {
            break;
        }
        if unsafe { IsWindowVisible(cur) } == 0 {
            continue;
        }
        let Some(cloaked) = is_window_cloaked(cur) else {
            continue;
        };
        if cloaked {
            continue;
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if unsafe { GetWindowRect(cur, &mut rect) } == 0 {
            continue;
        }
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if width < MIN_FLYOUT_SIZE_PX || height < MIN_FLYOUT_SIZE_PX {
            continue;
        }

        let class_len =
            unsafe { GetClassNameW(cur, class_buf.as_mut_ptr(), class_buf.len() as i32) };
        if class_len <= 0 {
            continue;
        }
        let class_name = String::from_utf16_lossy(&class_buf[..class_len as usize]);
        if !is_candidate_flyout_class(&class_name) {
            continue;
        }

        let mut pid = 0u32;
        unsafe {
            let _ = GetWindowThreadProcessId(cur, &mut pid);
        }
        if pid == 0 || pid == self_pid {
            continue;
        }
        let Some(exe_name) = process_exe_basename(pid) else {
            continue;
        };
        if is_shell_flyout_window(&exe_name, &class_name, true, false, width, height) {
            found.push(OpenFlyout { pid });
        }
    }
    found
}

fn is_window_cloaked(hwnd: HWND) -> Option<bool> {
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
    };
    if hr < 0 { None } else { Some(cloaked != 0) }
}

fn process_exe_basename(pid: u32) -> Option<String> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    if ok == 0 || len == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    full.rsplit(['\\', '/']).next().map(|s| s.to_string())
}

fn is_foreground_in_flyouts(open_flyouts: &[OpenFlyout]) -> bool {
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_null() {
        return false;
    }
    let mut fg_pid = 0u32;
    unsafe {
        let _ = GetWindowThreadProcessId(fg, &mut fg_pid);
    }
    fg_pid != 0 && open_flyouts.iter().any(|f| f.pid == fg_pid)
}

fn focus_preferred_or_shell_window(preferred_fg: Option<(isize, u32)>) {
    if force_restore_foreground_window(preferred_fg) {
        return;
    }
    let shell_hwnd = unsafe { GetShellWindow() };
    if !shell_hwnd.is_null() {
        unsafe {
            let _ = SetForegroundWindow(shell_hwnd);
        }
    }
}

fn send_escape_key() {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_ESCAPE,
                    wScan: 1,
                    dwFlags: 0,
                    time: 0,
                    dwExtraInfo: VEILLOCK_SYNTH_EXTRA_INFO,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_ESCAPE,
                    wScan: 1,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: VEILLOCK_SYNTH_EXTRA_INFO,
                },
            },
        },
    ];
    unsafe {
        let _ = SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        );
    }
}

/// 锁屏进入瞬间执行一次主动收起：优先将焦点切回锁屏前的业务窗口（无则回退桌面）触发 light-dismiss，
/// 若短暂等待后仍有弹层未关闭且确认前台属于该弹层进程，再补发注入 `VK_ESCAPE` 并归还业务窗口焦点。
pub fn dismiss_open_shell_flyouts_on_lock_entry_with_target(preferred_fg: Option<(isize, u32)>) {
    let open = find_open_shell_flyouts();
    if open.is_empty() {
        return;
    }
    focus_preferred_or_shell_window(preferred_fg);
    std::thread::sleep(LOCK_ENTRY_SETTLE_DELAY);
    let remaining = find_open_shell_flyouts();
    if !remaining.is_empty() && is_foreground_in_flyouts(&remaining) {
        send_escape_key();
        let _ = force_restore_foreground_window(preferred_fg);
    }
}

/// 锁屏运行期执行一次带状态机冷却的弹层收起，并将前台焦点归还给普通业务窗口（避免 `SearchHost.exe` 等高段弹层霸占焦点阻塞低权限 CUA）。
pub fn dismiss_open_shell_flyouts_guarded_with_target(
    state: &mut FlyoutDismissState,
    preferred_fg: Option<(isize, u32)>,
) -> bool {
    let open = find_open_shell_flyouts();
    let fg_is_flyout = !open.is_empty() && is_foreground_in_flyouts(&open);
    let action = state.decide(!open.is_empty(), fg_is_flyout, current_monotonic_ms());
    match action {
        DismissAction::None => {}
        DismissAction::FocusShellWindow => {
            crate::diag::log(&format!(
                "shell_flyout dismiss stray flyout count={} -> focus preferred_fg={preferred_fg:?}",
                open.len()
            ));
            focus_preferred_or_shell_window(preferred_fg);
        }
        DismissAction::SendEscapeToForegroundFlyout => {
            crate::diag::log("shell_flyout dismiss stray flyout -> send VK_ESCAPE + restore fg");
            send_escape_key();
            let _ = force_restore_foreground_window(preferred_fg);
        }
    }
    !open.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flyout_matcher_covers_shell_menus_and_excludes_taskbar_and_helpers() {
        assert!(is_shell_flyout_window(
            "StartMenuExperienceHost.exe",
            "Windows.UI.Core.CoreWindow",
            true,
            false,
            1920,
            1032
        ));
        assert!(is_shell_flyout_window(
            "startmenuexperiencehost.exe",
            "Xaml_WindowedPopupClass",
            true,
            false,
            192,
            259
        ));
        assert!(is_shell_flyout_window(
            "ShellExperienceHost.exe",
            "Windows.UI.Core.CoreWindow",
            true,
            false,
            360,
            1032
        ));
        assert!(is_shell_flyout_window(
            "SearchHost.exe",
            "Windows.UI.Core.CoreWindow",
            true,
            false,
            858,
            890
        ));
        assert!(is_shell_flyout_window(
            "SearchApp.exe",
            "Windows.UI.Core.CoreWindow",
            true,
            false,
            800,
            600
        ));
        assert!(is_shell_flyout_window(
            "ShellHost.exe",
            "ControlCenterWindow",
            true,
            false,
            380,
            420
        ));
        assert!(is_shell_flyout_window(
            "explorer.exe",
            "XamlExplorerHostIslandWindow",
            true,
            false,
            1920,
            1032
        ));
        assert!(is_shell_flyout_window(
            "explorer.exe",
            "TopLevelWindowForOverflowXamlIsland",
            true,
            false,
            234,
            234
        ));
        assert!(is_shell_flyout_window(
            "explorer.exe",
            "MultitaskingViewFrame",
            true,
            false,
            1920,
            1080
        ));

        // 排除 DWM 遮蔽态、不可见态、1x1 辅助窗口
        assert!(!is_shell_flyout_window(
            "StartMenuExperienceHost.exe",
            "Windows.UI.Core.CoreWindow",
            true,
            true,
            1920,
            1032
        ));
        assert!(!is_shell_flyout_window(
            "ShellHost.exe",
            "ControlCenterWindow",
            false,
            false,
            380,
            420
        ));
        assert!(!is_shell_flyout_window(
            "ShellExperienceHost.exe",
            "Windows.UI.Core.CoreWindow",
            true,
            false,
            1,
            1
        ));

        // 排除任务栏、系统设置、输入法宿主与普通应用
        assert!(!is_shell_flyout_window(
            "explorer.exe",
            "Shell_TrayWnd",
            true,
            false,
            1920,
            48
        ));
        assert!(!is_shell_flyout_window(
            "SystemSettings.exe",
            "Windows.UI.Core.CoreWindow",
            true,
            false,
            1200,
            800
        ));
        assert!(!is_shell_flyout_window(
            "TextInputHost.exe",
            "Windows.UI.Core.CoreWindow",
            true,
            false,
            400,
            300
        ));
    }

    #[test]
    fn dismiss_state_machine_focuses_first_guards_escape_and_resets() {
        let mut st = FlyoutDismissState::default();

        // 无弹层：无动作
        assert_eq!(st.decide(false, false, 100), DismissAction::None);

        // 首次检测到弹层：先尝试切前台到桌面
        assert_eq!(st.decide(true, true, 200), DismissAction::FocusShellWindow);
        // 冷却期内不重复触发
        assert_eq!(st.decide(true, true, 250), DismissAction::None);
        // 冷却后仍未收起且前台确属弹层：升级为补发 VK_ESCAPE
        assert_eq!(
            st.decide(true, true, 350),
            DismissAction::SendEscapeToForegroundFlyout
        );
        // 若前台并非弹层进程，绝不向外部应用发送 VK_ESCAPE，仅继续尝试切前台到桌面
        assert_eq!(st.decide(true, false, 500), DismissAction::FocusShellWindow);

        // 弹层消失后重置状态，下次再次打开仍从 FocusShellWindow 起步
        assert_eq!(st.decide(false, false, 600), DismissAction::None);
        assert_eq!(st.decide(true, true, 610), DismissAction::FocusShellWindow);
    }

    #[test]
    fn find_open_shell_flyouts_executes_without_panic() {
        let _ = find_open_shell_flyouts();
    }

    #[test]
    fn shell_flyout_guard_installs_and_cleanly_tears_down() {
        let dummy_hwnd = 1isize as HWND;
        let guard = ShellFlyoutGuard::install(dummy_hwnd).expect("win event hook should install");
        assert_eq!(guard.hooks.len(), 3);
        assert_ne!(FLYOUT_EVENT_TARGET_HWND.load(Ordering::Acquire), 0);
        drop(guard);
        assert_eq!(FLYOUT_EVENT_TARGET_HWND.load(Ordering::Acquire), 0);
        assert!(!FLYOUT_CHECK_PENDING.load(Ordering::Acquire));
    }
}
