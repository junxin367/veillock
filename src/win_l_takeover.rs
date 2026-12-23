//! Win+L 接管模块：启用后将 Windows `Win+L` 改为触发 VeilLock 隐私锁屏，而非系统锁屏。
//!
//! 实现原理（纯用户态、无自研内核驱动）：
//! 1. 备份当前用户的 `HKCU\Software\Microsoft\Windows\CurrentVersion\Policies\System\DisableLockWorkstation`
//!    原状态到 `HKCU\Software\VeilLock`（区分未设置 / 0 / 1），写入 `1` 并广播 `WM_SETTINGCHANGE("Policy")`，
//!    使 Windows 停止响应系统级 `Win+L` 锁屏（副作用：运行期间开始菜单 / Ctrl+Alt+Del 的「锁定」项也会被禁用）。
//! 2. 在独立 `THREAD_PRIORITY_HIGHEST` 线程安装轻量 `WH_KEYBOARD_LL` 钩子，仅拦截物理 `Win+L`
//!    （放行 AI 注入事件、普通 `Win` 键及其他 `Win+*` 组合键、`Ctrl/Alt/Shift+Win+L`），
//!    按下时吞掉 `L`、注入未分配虚键 `0xE8` 防止释放 `Win` 弹出开始菜单，并向宿主窗口投递锁屏请求。
//! 3. 关闭开关、正常退出、系统关机、卸载或下次启动发现配置未启用/防护未就绪时，
//!    严格按备份还原 `DisableLockWorkstation`（未由 VeilLock 写入的外部策略绝不改动）。

use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HWND, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, RegCloseKey,
    RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, HWND_BROADCAST, KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE, PeekMessageW,
    PostMessageW, PostThreadMessageW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, SetWindowsHookExW,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SETTINGCHANGE,
    WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::input_hook::{current_monotonic_ms, is_injected_keyboard_flags, send_win_menu_mask_tap};
use crate::messages::WM_APP_REQUEST_LOCK;
use crate::unlock_state::{
    VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
};
use crate::win_util::to_wide;

/// 字母 `L` 的虚拟键码。
pub const VK_L: u32 = b'L' as u32;

const POLICY_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Policies\System";
const POLICY_VALUE_NAME: &str = "DisableLockWorkstation";
const STATE_SUBKEY: &str = r"Software\VeilLock";
const STATE_APPLIED: &str = "WinLPolicyApplied";
const STATE_PREV_EXISTED: &str = "WinLPolicyPrevExisted";
const STATE_PREV_VALUE: &str = "WinLPolicyPrevValue";

static WATCH_ACTIVE: AtomicBool = AtomicBool::new(false);
static WATCH_TARGET_HWND: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static DETECTOR: std::cell::Cell<WinLDetector> = const { std::cell::Cell::new(WinLDetector::new()) };
}

/// `Win+L` 注册表策略与备份状态路径（便于单元测试在隔离临时子键验证）。
#[derive(Clone, Copy, Debug)]
struct PolicyPaths<'a> {
    policy_subkey: &'a str,
    state_subkey: &'a str,
}

const DEFAULT_POLICY_PATHS: PolicyPaths<'static> = PolicyPaths {
    policy_subkey: POLICY_SUBKEY,
    state_subkey: STATE_SUBKEY,
};

/// `Win+L` 检测状态机的处理决策。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WinLAction {
    /// 放行给系统与前台应用。
    PassThrough,
    /// 吞掉本次按键（不重复触发锁屏）。
    SwallowOnly,
    /// 吞掉本次 `L` 按下、注入 `0xE8` 菜单掩码并请求进入 VeilLock 隐私锁屏。
    SwallowAndLock,
}

/// 若吞掉的 `L` 键超过该时长仍未收到松键（例如 UAC/睡眠丢 KEYUP），自动复位状态避免下次 Win+L 被吞。
pub const SWALLOWED_L_TIMEOUT_MS: u64 = 1500;

/// 纯状态机：仅追踪被吞掉的 `L` 键（带超时自愈），修饰键以系统实时物理状态为准。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WinLDetector {
    l_swallowed_at_ms: Option<u64>,
}

impl WinLDetector {
    pub const fn new() -> Self {
        Self {
            l_swallowed_at_ms: None,
        }
    }

    pub fn process(
        &mut self,
        vk: u32,
        is_down: bool,
        injected: bool,
        os_win_down: bool,
        other_mods_down: bool,
        now_ms: u64,
    ) -> WinLAction {
        if let Some(at_ms) = self.l_swallowed_at_ms
            && now_ms.saturating_sub(at_ms) >= SWALLOWED_L_TIMEOUT_MS
        {
            self.l_swallowed_at_ms = None;
        }
        if injected || vk != VK_L {
            return WinLAction::PassThrough;
        }
        if !is_down {
            if self.l_swallowed_at_ms.take().is_some() {
                return WinLAction::SwallowOnly;
            }
            return WinLAction::PassThrough;
        }
        if self.l_swallowed_at_ms.is_some() {
            return WinLAction::SwallowOnly;
        }
        if os_win_down && !other_mods_down {
            self.l_swallowed_at_ms = Some(now_ms);
            WinLAction::SwallowAndLock
        } else {
            WinLAction::PassThrough
        }
    }
}

/// 应用 `DisableLockWorkstation = 1`（首次写入前先备份原状态）。
pub fn apply_disable_lock_policy() -> Result<(), String> {
    apply_disable_lock_policy_at(DEFAULT_POLICY_PATHS)?;
    broadcast_policy_change();
    Ok(())
}

/// 仅当 VeilLock 当前持有该策略标记时，按备份还原 `DisableLockWorkstation`。
pub fn restore_disable_lock_policy() -> Result<(), String> {
    let changed = restore_disable_lock_policy_at(DEFAULT_POLICY_PATHS)?;
    if changed {
        broadcast_policy_change();
    }
    Ok(())
}

trait PolicyDwordStore {
    fn read_dword(&self, subkey: &str, name: &str) -> Result<Option<u32>, String>;
    fn write_dword(&mut self, subkey: &str, name: &str, value: u32) -> Result<(), String>;
    fn delete_value(&mut self, subkey: &str, name: &str) -> Result<(), String>;
}

struct HkcuDwordStore;

impl PolicyDwordStore for HkcuDwordStore {
    fn read_dword(&self, subkey: &str, name: &str) -> Result<Option<u32>, String> {
        read_hkcu_dword(subkey, name)
    }
    fn write_dword(&mut self, subkey: &str, name: &str, value: u32) -> Result<(), String> {
        write_hkcu_dword(subkey, name, value)
    }
    fn delete_value(&mut self, subkey: &str, name: &str) -> Result<(), String> {
        delete_hkcu_value(subkey, name)
    }
}

fn apply_disable_lock_policy_at(paths: PolicyPaths<'_>) -> Result<(), String> {
    let mut store = HkcuDwordStore;
    apply_disable_lock_policy_with(&mut store, paths)
}

fn restore_disable_lock_policy_at(paths: PolicyPaths<'_>) -> Result<bool, String> {
    let mut store = HkcuDwordStore;
    restore_disable_lock_policy_with(&mut store, paths)
}

fn apply_disable_lock_policy_with<S: PolicyDwordStore>(
    store: &mut S,
    paths: PolicyPaths<'_>,
) -> Result<(), String> {
    let already_applied = store.read_dword(paths.state_subkey, STATE_APPLIED)? == Some(1);
    if !already_applied {
        let prev = store.read_dword(paths.policy_subkey, POLICY_VALUE_NAME)?;
        let (prev_existed, prev_value) = match prev {
            Some(val) => (1u32, val),
            None => (0u32, 0u32),
        };
        store.write_dword(paths.state_subkey, STATE_PREV_EXISTED, prev_existed)?;
        store.write_dword(paths.state_subkey, STATE_PREV_VALUE, prev_value)?;
        store.write_dword(paths.state_subkey, STATE_APPLIED, 1)?;
    }

    if let Err(err) = store.write_dword(paths.policy_subkey, POLICY_VALUE_NAME, 1) {
        if !already_applied {
            let _ = store.delete_value(paths.state_subkey, STATE_APPLIED);
            let _ = store.delete_value(paths.state_subkey, STATE_PREV_EXISTED);
            let _ = store.delete_value(paths.state_subkey, STATE_PREV_VALUE);
        }
        return Err(err);
    }
    Ok(())
}

/// 若确实修改并还原了策略则返回 `Ok(true)`；未持有标记时返回 `Ok(false)`。
fn restore_disable_lock_policy_with<S: PolicyDwordStore>(
    store: &mut S,
    paths: PolicyPaths<'_>,
) -> Result<bool, String> {
    let applied = store.read_dword(paths.state_subkey, STATE_APPLIED)?;
    if applied != Some(1) {
        return Ok(false);
    }
    let prev_existed = store.read_dword(paths.state_subkey, STATE_PREV_EXISTED)? == Some(1);
    if prev_existed {
        let prev_val = store
            .read_dword(paths.state_subkey, STATE_PREV_VALUE)?
            .unwrap_or(0);
        store.write_dword(paths.policy_subkey, POLICY_VALUE_NAME, prev_val)?;
    } else {
        store.delete_value(paths.policy_subkey, POLICY_VALUE_NAME)?;
    }
    let _ = store.delete_value(paths.state_subkey, STATE_APPLIED);
    let _ = store.delete_value(paths.state_subkey, STATE_PREV_EXISTED);
    let _ = store.delete_value(paths.state_subkey, STATE_PREV_VALUE);
    Ok(true)
}

fn read_hkcu_dword(subkey: &str, name: &str) -> Result<Option<u32>, String> {
    let subkey_w = to_wide(subkey);
    let name_w = to_wide(name);
    let mut hkey: HKEY = null_mut();
    let open_rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    if open_rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if open_rc != ERROR_SUCCESS {
        return Err(format!("打开注册表键失败（{subkey}，错误码 {open_rc}）"));
    }

    let mut value_type: u32 = 0;
    let mut data: u32 = 0;
    let mut size: u32 = size_of::<u32>() as u32;
    let query_rc = unsafe {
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
    if query_rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if query_rc != ERROR_SUCCESS {
        return Err(format!("读取注册表值失败（{name}，错误码 {query_rc}）"));
    }
    if value_type != REG_DWORD || size != size_of::<u32>() as u32 {
        return Ok(None);
    }
    Ok(Some(data))
}

fn write_hkcu_dword(subkey: &str, name: &str, value: u32) -> Result<(), String> {
    let subkey_w = to_wide(subkey);
    let name_w = to_wide(name);
    let mut hkey: HKEY = null_mut();
    let create_rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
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
    if create_rc != ERROR_SUCCESS {
        return Err(format!(
            "创建或打开注册表键失败（{subkey}，错误码 {create_rc}）"
        ));
    }
    let set_rc = unsafe {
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
    if set_rc != ERROR_SUCCESS {
        return Err(format!("写入注册表值失败（{name}，错误码 {set_rc}）"));
    }
    Ok(())
}

fn delete_hkcu_value(subkey: &str, name: &str) -> Result<(), String> {
    let subkey_w = to_wide(subkey);
    let name_w = to_wide(name);
    let mut hkey: HKEY = null_mut();
    let open_rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if open_rc == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    if open_rc != ERROR_SUCCESS {
        return Err(format!("打开注册表键失败（{subkey}，错误码 {open_rc}）"));
    }
    let del_rc = unsafe { RegDeleteValueW(hkey, name_w.as_ptr()) };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if del_rc != ERROR_SUCCESS && del_rc != ERROR_FILE_NOT_FOUND {
        return Err(format!("删除注册表值失败（{name}，错误码 {del_rc}）"));
    }
    Ok(())
}

fn broadcast_policy_change() {
    let policy = to_wide("Policy");
    let mut result: usize = 0;
    unsafe {
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            policy.as_ptr() as LPARAM,
            SMTO_ABORTIFHUNG,
            1000,
            &mut result,
        );
    }
}

/// 持有未锁屏期间监听物理 `Win+L` 的轻量独立线程；Drop 时可靠卸载钩子并退出线程。
pub struct WinLHookGuard {
    thread_id: u32,
    join_handle: Option<JoinHandle<()>>,
}

impl WinLHookGuard {
    pub fn install(target_hwnd: HWND) -> Result<Self, String> {
        if target_hwnd.is_null() {
            return Err("无法在空窗口句柄上安装 Win+L 监听钩子".to_string());
        }
        let target_raw = target_hwnd as isize;
        let (tx, rx) = mpsc::sync_channel::<Result<u32, String>>(1);

        let handle = thread::Builder::new()
            .name("veillock-winl-hook".to_string())
            .spawn(move || {
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                    let mut init_msg: MSG = std::mem::zeroed();
                    let _ = PeekMessageW(&mut init_msg, null_mut(), 0, 0, PM_NOREMOVE);
                }
                DETECTOR.with(|cell| cell.set(WinLDetector::new()));
                WATCH_TARGET_HWND.store(target_raw, Ordering::Release);
                WATCH_ACTIVE.store(true, Ordering::Release);

                let hinstance = unsafe { GetModuleHandleW(null()) };
                let kb_hook =
                    unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(win_l_proc), hinstance, 0) };
                if kb_hook.is_null() {
                    WATCH_ACTIVE.store(false, Ordering::Release);
                    WATCH_TARGET_HWND.store(0, Ordering::Release);
                    let _ = tx.send(Err("安装 Win+L 监听钩子（WH_KEYBOARD_LL）失败".to_string()));
                    return;
                }

                let tid = unsafe { GetCurrentThreadId() };
                if tx.send(Ok(tid)).is_err() {
                    WATCH_ACTIVE.store(false, Ordering::Release);
                    WATCH_TARGET_HWND.store(0, Ordering::Release);
                    unsafe {
                        let _ = UnhookWindowsHookEx(kb_hook);
                    }
                    return;
                }

                unsafe {
                    let mut msg: MSG = std::mem::zeroed();
                    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {}

                    WATCH_ACTIVE.store(false, Ordering::Release);
                    WATCH_TARGET_HWND.store(0, Ordering::Release);
                    let _ = UnhookWindowsHookEx(kb_hook);
                }
            })
            .map_err(|e| format!("创建 Win+L 监听线程失败：{e}"))?;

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
                Err("Win+L 监听线程异常退出".to_string())
            }
        }
    }
}

impl Drop for WinLHookGuard {
    fn drop(&mut self) {
        WATCH_ACTIVE.store(false, Ordering::Release);
        WATCH_TARGET_HWND.store(0, Ordering::Release);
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

#[inline]
fn is_os_key_down(vk: u32) -> bool {
    unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 }
}

#[inline]
fn any_other_modifier_down() -> bool {
    is_os_key_down(VK_LCONTROL)
        || is_os_key_down(VK_RCONTROL)
        || is_os_key_down(VK_LMENU)
        || is_os_key_down(VK_RMENU)
        || is_os_key_down(VK_LSHIFT)
        || is_os_key_down(VK_RSHIFT)
}

fn send_menu_mask_key() {
    send_win_menu_mask_tap();
}

unsafe extern "system" fn win_l_proc(n_code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if n_code < 0 || !WATCH_ACTIVE.load(Ordering::Acquire) {
        return unsafe { CallNextHookEx(null_mut(), n_code, w_param, l_param) };
    }

    let info = unsafe { &*(l_param as *const KBDLLHOOKSTRUCT) };
    let msg = w_param as u32;
    let is_down = match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return unsafe { CallNextHookEx(null_mut(), n_code, w_param, l_param) },
    };

    let injected = is_injected_keyboard_flags(info.flags);
    let os_win_down =
        !injected && info.vkCode == VK_L && (is_os_key_down(VK_LWIN) || is_os_key_down(VK_RWIN));
    let other_mods = !injected && info.vkCode == VK_L && is_down && any_other_modifier_down();

    let now_ms = current_monotonic_ms();
    let action = DETECTOR.with(|cell| {
        let mut detector = cell.get();
        let act = detector.process(
            info.vkCode,
            is_down,
            injected,
            os_win_down,
            other_mods,
            now_ms,
        );
        cell.set(detector);
        act
    });

    match action {
        WinLAction::PassThrough => unsafe { CallNextHookEx(null_mut(), n_code, w_param, l_param) },
        WinLAction::SwallowOnly => 1,
        WinLAction::SwallowAndLock => {
            crate::diag::log("win_l_proc SwallowAndLock -> send 0xE8 mask + request lock");
            send_menu_mask_key();
            let hwnd = WATCH_TARGET_HWND.load(Ordering::Acquire) as HWND;
            if !hwnd.is_null() {
                unsafe {
                    let _ = PostMessageW(hwnd, WM_APP_REQUEST_LOCK, VK_L as WPARAM, 0);
                }
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Registry::RegDeleteTreeW;

    fn delete_hkcu_tree(subkey: &str) {
        let subkey_w = to_wide(subkey);
        unsafe {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, subkey_w.as_ptr());
        }
    }

    #[test]
    fn detector_swallows_plain_win_l_and_prevents_repeats_and_stray_keyup() {
        let mut d = WinLDetector::new();

        // 单独按 L 不拦截
        assert_eq!(
            d.process(VK_L, true, false, false, false, 100),
            WinLAction::PassThrough
        );
        assert_eq!(
            d.process(VK_L, false, false, false, false, 120),
            WinLAction::PassThrough
        );

        // Win + L 触发锁定；连发吞掉不重触发；抬起 L 吞掉
        assert_eq!(
            d.process(VK_LWIN, true, false, true, false, 200),
            WinLAction::PassThrough
        );
        assert_eq!(
            d.process(VK_L, true, false, true, false, 210),
            WinLAction::SwallowAndLock
        );
        assert_eq!(
            d.process(VK_L, true, false, true, false, 250),
            WinLAction::SwallowOnly
        );
        assert_eq!(
            d.process(VK_L, false, false, true, false, 300),
            WinLAction::SwallowOnly
        );
        assert_eq!(
            d.process(VK_LWIN, false, false, false, false, 310),
            WinLAction::PassThrough
        );

        // 即使此前见过 RWin/LWin 按下，只要 OS 实时状态未按下 Win（如跨 UAC 丢 KEYUP），普通 L 必须放行
        assert_eq!(
            d.process(VK_RWIN, true, false, true, false, 400),
            WinLAction::PassThrough
        );
        assert_eq!(
            d.process(VK_L, true, false, false, false, 410),
            WinLAction::PassThrough
        );

        // 若 L 的 KEYUP 丢失（如睡眠/UAC），超过 SWALLOWED_L_TIMEOUT_MS 后自动自愈，下次 Win+L 可立即再次锁定
        assert_eq!(
            d.process(VK_L, true, false, true, false, 500),
            WinLAction::SwallowAndLock
        );
        assert_eq!(
            d.process(VK_L, true, false, true, false, 500 + 200),
            WinLAction::SwallowOnly
        );
        assert_eq!(
            d.process(VK_L, true, false, true, false, 500 + SWALLOWED_L_TIMEOUT_MS),
            WinLAction::SwallowAndLock
        );
        assert_eq!(
            d.process(
                VK_L,
                false,
                false,
                true,
                false,
                520 + SWALLOWED_L_TIMEOUT_MS
            ),
            WinLAction::SwallowOnly
        );

        // 带 Ctrl/Alt/Shift 的 Win+L 放行
        assert_eq!(
            d.process(VK_L, true, false, true, true, 3000),
            WinLAction::PassThrough
        );
        assert_eq!(
            d.process(VK_L, false, false, true, true, 3010),
            WinLAction::PassThrough
        );

        // 其他 Win 组合键放行
        assert_eq!(
            d.process(b'E' as u32, true, false, true, false, 3020),
            WinLAction::PassThrough
        );

        // AI 注入的 Win+L 放行
        assert_eq!(
            d.process(VK_L, true, true, true, false, 3030),
            WinLAction::PassThrough
        );
    }

    #[derive(Default)]
    struct MemoryDwordStore {
        entries: std::collections::HashMap<(String, String), u32>,
    }

    impl PolicyDwordStore for MemoryDwordStore {
        fn read_dword(&self, subkey: &str, name: &str) -> Result<Option<u32>, String> {
            Ok(self
                .entries
                .get(&(subkey.to_string(), name.to_string()))
                .copied())
        }
        fn write_dword(&mut self, subkey: &str, name: &str, value: u32) -> Result<(), String> {
            self.entries
                .insert((subkey.to_string(), name.to_string()), value);
            Ok(())
        }
        fn delete_value(&mut self, subkey: &str, name: &str) -> Result<(), String> {
            self.entries.remove(&(subkey.to_string(), name.to_string()));
            Ok(())
        }
    }

    fn verify_policy_backup_and_restore_suite<S: PolicyDwordStore>(
        store: &mut S,
        paths: PolicyPaths<'_>,
    ) {
        // 1. 原本不存在：应用写入 1，恢复后删除；重复应用不覆盖原始备份
        apply_disable_lock_policy_with(store, paths).unwrap();
        assert_eq!(
            store
                .read_dword(paths.policy_subkey, POLICY_VALUE_NAME)
                .unwrap(),
            Some(1)
        );
        assert_eq!(
            store.read_dword(paths.state_subkey, STATE_APPLIED).unwrap(),
            Some(1)
        );
        apply_disable_lock_policy_with(store, paths).unwrap();
        assert_eq!(
            store
                .read_dword(paths.state_subkey, STATE_PREV_EXISTED)
                .unwrap(),
            Some(0)
        );
        assert!(restore_disable_lock_policy_with(store, paths).unwrap());
        assert_eq!(
            store
                .read_dword(paths.policy_subkey, POLICY_VALUE_NAME)
                .unwrap(),
            None
        );
        assert_eq!(
            store.read_dword(paths.state_subkey, STATE_APPLIED).unwrap(),
            None
        );

        // 2. 原本为 0：恢复后还原为 0
        store
            .write_dword(paths.policy_subkey, POLICY_VALUE_NAME, 0)
            .unwrap();
        apply_disable_lock_policy_with(store, paths).unwrap();
        assert_eq!(
            store
                .read_dword(paths.policy_subkey, POLICY_VALUE_NAME)
                .unwrap(),
            Some(1)
        );
        assert!(restore_disable_lock_policy_with(store, paths).unwrap());
        assert_eq!(
            store
                .read_dword(paths.policy_subkey, POLICY_VALUE_NAME)
                .unwrap(),
            Some(0)
        );

        // 3. 外部策略原本为 1：恢复后仍保留 1；无标记时 restore 不触碰外部策略
        store
            .write_dword(paths.policy_subkey, POLICY_VALUE_NAME, 1)
            .unwrap();
        assert!(!restore_disable_lock_policy_with(store, paths).unwrap());
        assert_eq!(
            store
                .read_dword(paths.policy_subkey, POLICY_VALUE_NAME)
                .unwrap(),
            Some(1)
        );
        apply_disable_lock_policy_with(store, paths).unwrap();
        assert!(restore_disable_lock_policy_with(store, paths).unwrap());
        assert_eq!(
            store
                .read_dword(paths.policy_subkey, POLICY_VALUE_NAME)
                .unwrap(),
            Some(1)
        );
    }

    #[test]
    fn policy_backup_and_restore_preserves_original_state() {
        let root = format!(r"Software\VeilLock_UnitTest_{}", std::process::id());
        let policy_key = format!(r"{root}\Policy");
        let state_key = format!(r"{root}\State");
        let paths = PolicyPaths {
            policy_subkey: &policy_key,
            state_subkey: &state_key,
        };

        // 先在确定性内存存储上验证全部状态转移（不受受限 CI/沙箱令牌影响）
        let mut mem_store = MemoryDwordStore::default();
        verify_policy_backup_and_restore_suite(&mut mem_store, paths);

        // 若当前执行令牌具备 HKCU 写入权限，再在真实注册表上跑完整套验证并清理
        delete_hkcu_tree(&root);
        if write_hkcu_dword(&state_key, "__probe", 1).is_ok() {
            delete_hkcu_tree(&root);
            let mut hkcu_store = HkcuDwordStore;
            verify_policy_backup_and_restore_suite(&mut hkcu_store, paths);
            delete_hkcu_tree(&root);
        }
    }

    #[test]
    fn win_l_hook_thread_installs_and_cleanly_tears_down() {
        let dummy_hwnd = 1isize as HWND;
        let guard = WinLHookGuard::install(dummy_hwnd).expect("win+l hook thread should start");
        assert!(WATCH_ACTIVE.load(Ordering::Acquire));
        assert_ne!(guard.thread_id, 0);
        drop(guard);
        assert!(!WATCH_ACTIVE.load(Ordering::Acquire));
        assert_eq!(WATCH_TARGET_HWND.load(Ordering::Acquire), 0);
    }
}
