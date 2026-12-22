//! 物理键鼠拦截、独立高优先级钩子线程、Raw Input 硬件键盘兜底与 AI 注入放行：
//! - 低级键鼠钩子（WH_KEYBOARD_LL / WH_MOUSE_LL）运行在独立的 THREAD_PRIORITY_HIGHEST 专用线程中，
//!   与主 UI/GDI 绘制彻底隔离，回调内仅做原子判断 + PostMessageW + 返回 1（< 0.05ms），
//!   从根源杜绝 Windows LowLevelHooksTimeout 静默摘钩，确保物理 Alt+Tab / Win+Tab / Win /
//!   Ctrl+Shift+Esc / 第三方热键全部被拦截。
//! - 放行带有 LLKHF_INJECTED / LLMHF_INJECTED（含 LOWER_IL）标志的软件模拟输入（AI CUA）。
//! - Raw Input 硬件兜底（WM_INPUT + RIDEV_INPUTSINK）：仅接收 hDevice != NULL 的真实物理键盘包，
//!   同时配合 LAST_LL_KB_EVENT_MS 检测低级钩子是否失联以触发自动重挂自愈。

use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, SendInput,
};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LLKHF_LOWER_IL_INJECTED,
    LLMHF_INJECTED, LLMHF_LOWER_IL_INJECTED, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW,
    PostMessageW, PostThreadMessageW, RI_KEY_BREAK, RI_KEY_E0, SetWindowsHookExW,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN,
    WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WM_XBUTTONDOWN,
};

use crate::messages::{WM_APP_PHYS_KEY, WM_APP_PHYS_MOUSE_BLOCKED};
use crate::unlock_state::{
    VK_CAPITAL, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_NUMLOCK,
    VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};

static HOOK_ACTIVE: AtomicBool = AtomicBool::new(false);
static TARGET_HWND: AtomicIsize = AtomicIsize::new(0);
static LAST_MOUSE_NOTIFY_MS: AtomicU64 = AtomicU64::new(0);
static LAST_LL_KB_EVENT_MS: AtomicU64 = AtomicU64::new(0);
static PROCESS_START: OnceLock<Instant> = OnceLock::new();

const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
const HID_USAGE_GENERIC_KEYBOARD: u16 = 0x06;
const SCANCODE_RSHIFT: u16 = 0x36;

/// 进程内单调递增毫秒时间戳（从 1 起步，0 表示从未收到事件）。
pub fn current_monotonic_ms() -> u64 {
    PROCESS_START
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis() as u64
        + 1
}

/// 最近一次低级键盘钩子收到物理按键的单调毫秒时间戳（0 表示本次锁定尚未收到）。
pub fn last_ll_keyboard_event_ms() -> u64 {
    LAST_LL_KB_EVENT_MS.load(Ordering::Acquire)
}

/// 当 Raw Input 收到物理按键按下而低级键盘钩子在 120ms 内未触发时，判定低级钩子可能被系统摘除
/// 或被后装钩子抢占，限频（>= 1000ms）触发自动重建低级钩子以重新置顶钩子链。
pub fn should_reinstall_hook_after_raw_input(
    now_ms: u64,
    last_ll_ms: u64,
    last_reinstall_ms: u64,
) -> bool {
    let ll_missed = last_ll_ms == 0 || now_ms.saturating_sub(last_ll_ms) > 120;
    let cooldown_passed =
        last_reinstall_ms == 0 || now_ms.saturating_sub(last_reinstall_ms) >= 1000;
    ll_missed && cooldown_passed
}

/// 判断键盘事件是否来自软件/AI 注入（含跨权限 LOWER_IL 注入，应直接放行）。
#[inline]
pub fn is_injected_keyboard_flags(flags: u32) -> bool {
    (flags & (LLKHF_INJECTED | LLKHF_LOWER_IL_INJECTED)) != 0
}

/// 判断鼠标事件是否来自软件/AI 注入（含跨权限 LOWER_IL 注入，应直接放行）。
#[inline]
pub fn is_injected_mouse_flags(flags: u32) -> bool {
    (flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED)) != 0
}

/// 判断低级键盘钩子中的物理按键是否放行给系统处理。
/// 锁屏期间仅放行 Caps Lock（VK_CAPITAL），让物理指示灯与系统大小写状态照常切换；其余物理按键全部拦截。
#[inline]
pub fn should_pass_through_physical_key(vk: u32) -> bool {
    vk == VK_CAPITAL
}

/// 判断鼠标消息是否属于值得触发提示的点击/滚轮动作（纯移动不刷屏）。
#[inline]
pub fn is_mouse_notice_message(msg: u32) -> bool {
    matches!(
        msg,
        WM_LBUTTONDOWN
            | WM_RBUTTONDOWN
            | WM_MBUTTONDOWN
            | WM_XBUTTONDOWN
            | WM_MOUSEWHEEL
            | WM_MOUSEHWHEEL
    )
}

/// 将 Raw Input 的 RAWKEYBOARD 字段归一化为 (精确虚拟键码, is_down)。
/// 忽略 0xFF 伪前缀包，并将通用 Shift/Ctrl/Alt 细分为左右修饰键。
pub fn normalize_raw_keyboard_vk(vkey: u16, make_code: u16, flags: u16) -> Option<(u32, bool)> {
    if vkey == 0 || vkey == 0xFF {
        return None;
    }
    let is_e0 = (flags as u32 & RI_KEY_E0) != 0;
    let is_down = (flags as u32 & RI_KEY_BREAK) == 0;
    let normalized_vk = match vkey as u32 {
        VK_SHIFT => {
            if make_code == SCANCODE_RSHIFT {
                VK_RSHIFT
            } else {
                VK_LSHIFT
            }
        }
        VK_CONTROL => {
            if is_e0 {
                VK_RCONTROL
            } else {
                VK_LCONTROL
            }
        }
        VK_MENU => {
            if is_e0 {
                VK_RMENU
            } else {
                VK_LMENU
            }
        }
        other => other,
    };
    Some((normalized_vk, is_down))
}

/// 解析 WM_INPUT 消息中的硬件键盘事件；
/// `hDevice == NULL` 表示软件/AI 通过 SendInput 注入的模拟键盘，直接返回 None 放行。
pub fn parse_raw_keyboard_event(l_param: LPARAM) -> Option<(u32, bool)> {
    let mut size = size_of::<RAWINPUT>() as u32;
    let mut raw: RAWINPUT = unsafe { std::mem::zeroed() };
    let copied = unsafe {
        GetRawInputData(
            l_param as HRAWINPUT,
            RID_INPUT,
            (&mut raw as *mut RAWINPUT).cast(),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if copied == u32::MAX || raw.header.dwType != RIM_TYPEKEYBOARD {
        return None;
    }
    if raw.header.hDevice.is_null() {
        // 软件/AI 模拟输入不具备物理设备句柄，绝不误收进密码框
        return None;
    }
    let kb = unsafe { raw.data.keyboard };
    normalize_raw_keyboard_vk(kb.VKey, kb.MakeCode, kb.Flags)
}

/// 读取当前 CapsLock 与 NumLock 的系统切换灯状态。
pub fn read_toggle_key_states() -> (bool, bool) {
    unsafe {
        let caps = (GetKeyState(VK_CAPITAL as i32) & 0x0001) != 0;
        let num = (GetKeyState(VK_NUMLOCK as i32) & 0x0001) != 0;
        (caps, num)
    }
}

/// 检测指定虚拟键当前是否处于物理按下状态。
pub fn is_key_physically_down(vk: u32) -> bool {
    unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

/// 进入锁屏前，通过软件注入主动释放当前正被按住的系统修饰键与触发键，
/// 防止按快捷键锁屏时遗留 Ctrl/Alt/Shift/Win 卡键状态干扰后续 AI CUA 操作或 Windows Shell。
pub fn release_held_modifiers(extra_vk: Option<u32>) {
    const MODIFIERS: [u32; 8] = [
        VK_LCONTROL,
        VK_RCONTROL,
        VK_LMENU,
        VK_RMENU,
        VK_LSHIFT,
        VK_RSHIFT,
        VK_LWIN,
        VK_RWIN,
    ];

    let mut inputs: Vec<INPUT> = Vec::with_capacity(9);
    for vk in MODIFIERS {
        if is_key_physically_down(vk) {
            inputs.push(make_keyup_input(vk));
        }
    }
    if let Some(vk) = extra_vk
        && !MODIFIERS.contains(&vk)
        && is_key_physically_down(vk)
    {
        inputs.push(make_keyup_input(vk));
    }

    if !inputs.is_empty() {
        unsafe {
            let _ = SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<INPUT>() as i32,
            );
        }
    }
}

fn make_keyup_input(vk: u32) -> INPUT {
    let mut flags = KEYEVENTF_KEYUP;
    if matches!(vk, VK_RCONTROL | VK_RMENU | VK_LWIN | VK_RWIN) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk as u16,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// 持有运行低级键鼠钩子的独立高优先级线程；Drop 时可靠发 WM_QUIT 卸载并等待线程退出。
pub struct InputHookGuard {
    thread_id: u32,
    join_handle: Option<JoinHandle<()>>,
}

impl InputHookGuard {
    pub fn install(target_hwnd: HWND) -> Result<Self, String> {
        if target_hwnd.is_null() {
            return Err("无法在空窗口句柄上安装输入钩子".to_string());
        }
        let target_raw = target_hwnd as isize;
        let (tx, rx) = mpsc::sync_channel::<Result<u32, String>>(1);

        let handle = thread::Builder::new()
            .name("veillock-hook".to_string())
            .spawn(move || {
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                    // 预先创建当前线程的 Win32 消息队列，确保后续 Drop 投递 WM_QUIT 必然成功
                    let mut init_msg: MSG = std::mem::zeroed();
                    let _ = PeekMessageW(&mut init_msg, null_mut(), 0, 0, PM_NOREMOVE);
                }

                TARGET_HWND.store(target_raw, Ordering::Release);
                LAST_MOUSE_NOTIFY_MS.store(0, Ordering::Relaxed);
                LAST_LL_KB_EVENT_MS.store(0, Ordering::Release);
                HOOK_ACTIVE.store(true, Ordering::Release);

                let hinstance = unsafe { GetModuleHandleW(null()) };
                let kb_hook =
                    unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), hinstance, 0) };
                if kb_hook.is_null() {
                    HOOK_ACTIVE.store(false, Ordering::Release);
                    TARGET_HWND.store(0, Ordering::Release);
                    let _ = tx.send(Err("安装低级键盘钩子（WH_KEYBOARD_LL）失败".to_string()));
                    return;
                }

                let mouse_hook =
                    unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), hinstance, 0) };
                if mouse_hook.is_null() {
                    unsafe {
                        let _ = UnhookWindowsHookEx(kb_hook);
                    }
                    HOOK_ACTIVE.store(false, Ordering::Release);
                    TARGET_HWND.store(0, Ordering::Release);
                    let _ = tx.send(Err("安装低级鼠标钩子（WH_MOUSE_LL）失败".to_string()));
                    return;
                }

                let tid = unsafe { GetCurrentThreadId() };
                if tx.send(Ok(tid)).is_err() {
                    HOOK_ACTIVE.store(false, Ordering::Release);
                    TARGET_HWND.store(0, Ordering::Release);
                    unsafe {
                        let _ = UnhookWindowsHookEx(mouse_hook);
                        let _ = UnhookWindowsHookEx(kb_hook);
                    }
                    return;
                }

                unsafe {
                    let mut msg: MSG = std::mem::zeroed();
                    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {}

                    HOOK_ACTIVE.store(false, Ordering::Release);
                    TARGET_HWND.store(0, Ordering::Release);
                    let _ = UnhookWindowsHookEx(mouse_hook);
                    let _ = UnhookWindowsHookEx(kb_hook);
                }
            })
            .map_err(|e| format!("创建独立键鼠钩子线程失败：{e}"))?;

        match rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self {
                thread_id,
                join_handle: Some(handle),
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err("独立键鼠钩子线程异常退出".to_string())
            }
        }
    }
}

impl Drop for InputHookGuard {
    fn drop(&mut self) {
        HOOK_ACTIVE.store(false, Ordering::Release);
        TARGET_HWND.store(0, Ordering::Release);
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
            }
            self.thread_id = 0;
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

/// 锁屏期间注册后台 Raw Input 键盘监听（RIDEV_INPUTSINK），Drop 时自动注销。
pub struct RawKeyboardGuard {
    registered: bool,
}

impl RawKeyboardGuard {
    pub fn register(target_hwnd: HWND) -> Result<Self, String> {
        if target_hwnd.is_null() {
            return Err("无法在空窗口句柄上注册 Raw Input 键盘监听".to_string());
        }
        let device = RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_KEYBOARD,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: target_hwnd,
        };
        let ok =
            unsafe { RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32) != 0 };
        if !ok {
            return Err("注册后台硬件键盘监听（RegisterRawInputDevices）失败".to_string());
        }
        Ok(Self { registered: true })
    }
}

impl Drop for RawKeyboardGuard {
    fn drop(&mut self) {
        if self.registered {
            let device = RAWINPUTDEVICE {
                usUsagePage: HID_USAGE_PAGE_GENERIC,
                usUsage: HID_USAGE_GENERIC_KEYBOARD,
                dwFlags: RIDEV_REMOVE,
                hwndTarget: null_mut(),
            };
            unsafe {
                let _ = RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32);
            }
            self.registered = false;
        }
    }
}

unsafe extern "system" fn keyboard_proc(n_code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if n_code < 0 || !HOOK_ACTIVE.load(Ordering::Acquire) {
        return unsafe { CallNextHookEx(null_mut(), n_code, w_param, l_param) };
    }

    let info = unsafe { &*(l_param as *const KBDLLHOOKSTRUCT) };
    if is_injected_keyboard_flags(info.flags) {
        // AI / 软件通过 SendInput 注入的键盘事件（含低完整性进程注入），直接放行
        return unsafe { CallNextHookEx(null_mut(), n_code, w_param, l_param) };
    }

    LAST_LL_KB_EVENT_MS.store(current_monotonic_ms(), Ordering::Release);

    let msg = w_param as u32;
    let is_down = match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => Some(1isize),
        WM_KEYUP | WM_SYSKEYUP => Some(0isize),
        _ => None,
    };

    if let Some(down_flag) = is_down {
        let hwnd = TARGET_HWND.load(Ordering::Acquire) as HWND;
        if !hwnd.is_null() {
            unsafe {
                let _ = PostMessageW(hwnd, WM_APP_PHYS_KEY, info.vkCode as WPARAM, down_flag);
            }
        }
    }

    if should_pass_through_physical_key(info.vkCode) {
        return unsafe { CallNextHookEx(null_mut(), n_code, w_param, l_param) };
    }

    // 吞掉其余真实物理键盘输入（含 Alt+Tab / Win+Tab / Win / Ctrl+Shift+Esc 等系统切换快捷键）
    1
}

unsafe extern "system" fn mouse_proc(n_code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if n_code < 0 || !HOOK_ACTIVE.load(Ordering::Acquire) {
        return unsafe { CallNextHookEx(null_mut(), n_code, w_param, l_param) };
    }

    let info = unsafe { &*(l_param as *const MSLLHOOKSTRUCT) };
    if is_injected_mouse_flags(info.flags) {
        // AI / 软件通过 SendInput 注入的鼠标事件（含低完整性进程注入），直接放行
        return unsafe { CallNextHookEx(null_mut(), n_code, w_param, l_param) };
    }

    if is_mouse_notice_message(w_param as u32) {
        let now_ms = current_monotonic_ms();
        let prev = LAST_MOUSE_NOTIFY_MS.load(Ordering::Relaxed);
        if now_ms.saturating_sub(prev) >= 800
            && LAST_MOUSE_NOTIFY_MS
                .compare_exchange(prev, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            let hwnd = TARGET_HWND.load(Ordering::Acquire) as HWND;
            if !hwnd.is_null() {
                unsafe {
                    let _ = PostMessageW(hwnd, WM_APP_PHYS_MOUSE_BLOCKED, 0, 0);
                }
            }
        }
    }

    // 吞掉真实物理鼠标移动、点击与滚轮
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injected_flags_classification() {
        assert!(!is_injected_keyboard_flags(0));
        assert!(is_injected_keyboard_flags(LLKHF_INJECTED));
        assert!(is_injected_keyboard_flags(LLKHF_LOWER_IL_INJECTED));
        assert!(is_injected_keyboard_flags(LLKHF_INJECTED | 0x01));

        assert!(!is_injected_mouse_flags(0));
        assert!(is_injected_mouse_flags(LLMHF_INJECTED));
        assert!(is_injected_mouse_flags(LLMHF_LOWER_IL_INJECTED));
    }

    #[test]
    fn physical_key_pass_through_allows_caps_lock_only() {
        assert!(should_pass_through_physical_key(VK_CAPITAL));
        assert!(!should_pass_through_physical_key(b'A' as u32));
        assert!(!should_pass_through_physical_key(VK_LWIN));
        assert!(!should_pass_through_physical_key(VK_MENU));
        assert!(!should_pass_through_physical_key(VK_NUMLOCK));
    }

    #[test]
    fn mouse_notice_filter_skips_mousemove() {
        assert!(is_mouse_notice_message(WM_LBUTTONDOWN));
        assert!(is_mouse_notice_message(WM_MOUSEWHEEL));
        assert!(!is_mouse_notice_message(0x0200)); // WM_MOUSEMOVE
    }

    #[test]
    fn raw_keyboard_normalization_distinguishes_sides_and_ignores_fake_prefix() {
        assert_eq!(normalize_raw_keyboard_vk(0xFF, 0x2A, 0), None);
        assert_eq!(normalize_raw_keyboard_vk(0, 0, 0), None);
        assert_eq!(
            normalize_raw_keyboard_vk(VK_SHIFT as u16, 0x2A, 0),
            Some((VK_LSHIFT, true))
        );
        assert_eq!(
            normalize_raw_keyboard_vk(VK_SHIFT as u16, SCANCODE_RSHIFT, RI_KEY_BREAK as u16),
            Some((VK_RSHIFT, false))
        );
        assert_eq!(
            normalize_raw_keyboard_vk(VK_CONTROL as u16, 0x1D, 0),
            Some((VK_LCONTROL, true))
        );
        assert_eq!(
            normalize_raw_keyboard_vk(VK_CONTROL as u16, 0x1D, RI_KEY_E0 as u16),
            Some((VK_RCONTROL, true))
        );
        assert_eq!(
            normalize_raw_keyboard_vk(VK_MENU as u16, 0x38, (RI_KEY_E0 | RI_KEY_BREAK) as u16),
            Some((VK_RMENU, false))
        );
        assert_eq!(
            normalize_raw_keyboard_vk(b'A' as u16, 0x1E, 0),
            Some((b'A' as u32, true))
        );
    }

    #[test]
    fn hook_self_heal_decision_respects_ll_recency_and_rate_limit() {
        // 首次进入锁屏且 LL 钩子从未触发，收到 RawInput 时应触发重挂
        assert!(should_reinstall_hook_after_raw_input(500, 0, 0));
        // LL 钩子 20ms 前刚触发过，说明钩子健康，不重挂
        assert!(!should_reinstall_hook_after_raw_input(500, 480, 0));
        // LL 钩子已失联 > 120ms，但 300ms 前刚重挂过，受限频保护不抖动
        assert!(!should_reinstall_hook_after_raw_input(1300, 100, 1000));
        // 超过 1000ms 冷却后允许再次重挂
        assert!(should_reinstall_hook_after_raw_input(2100, 100, 1000));
    }

    #[test]
    fn dedicated_hook_thread_installs_and_cleanly_tears_down() {
        let dummy_hwnd = 1isize as HWND;
        let guard =
            InputHookGuard::install(dummy_hwnd).expect("dedicated hook thread should start");
        assert!(HOOK_ACTIVE.load(Ordering::Acquire));
        assert_ne!(guard.thread_id, 0);
        drop(guard);
        assert!(!HOOK_ACTIVE.load(Ordering::Acquire));
        assert_eq!(TARGET_HWND.load(Ordering::Acquire), 0);
    }
}
