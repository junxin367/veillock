//! 锁屏解锁状态机：
//! - 独立跟踪物理修饰键与时间戳，丢失 KEYUP（如 Ctrl+Alt+Del / Win+L / UAC）时自动超时自愈；
//! - 支持 WH_KEYBOARD_LL 与 WM_INPUT 双通道跨源去重，不丢连打、不重复输入；
//! - 将物理虚拟键码转为 ASCII 密码字符，支持失败节流、光标闪烁与敏感内存清零。

use std::time::{Duration, Instant};

use crate::config::LockBackground;
use crate::crypto::{MAX_PASSWORD_LEN, zeroize_bytes};

pub const MAX_CONSECUTIVE_FAILURES: u32 = 5;
pub const FAILURE_COOLDOWN: Duration = Duration::from_secs(3);
/// 非 Shift 修饰键（Ctrl/Alt/Win）若超过该时长既无松键也无连发，判定为丢失 KEYUP 并自动复位。
pub const STALE_MODIFIER_TIMEOUT: Duration = Duration::from_millis(1500);
/// 低级钩子与 Raw Input 双通道间的跨源去重窗口。
pub const CROSS_SOURCE_DEDUP_WINDOW: Duration = Duration::from_millis(30);

// 标准 Windows 虚拟键码常量，纯数值定义方便跨模块和单元测试复用
pub const VK_BACK: u32 = 0x08;
pub const VK_RETURN: u32 = 0x0D;
pub const VK_SHIFT: u32 = 0x10;
pub const VK_CONTROL: u32 = 0x11;
pub const VK_MENU: u32 = 0x12;
pub const VK_CAPITAL: u32 = 0x14;
pub const VK_ESCAPE: u32 = 0x1B;
pub const VK_SPACE: u32 = 0x20;
pub const VK_LWIN: u32 = 0x5B;
pub const VK_RWIN: u32 = 0x5C;
pub const VK_NUMPAD0: u32 = 0x60;
pub const VK_NUMPAD9: u32 = 0x69;
pub const VK_MULTIPLY: u32 = 0x6A;
pub const VK_ADD: u32 = 0x6B;
pub const VK_SUBTRACT: u32 = 0x6D;
pub const VK_DECIMAL: u32 = 0x6E;
pub const VK_DIVIDE: u32 = 0x6F;
pub const VK_NUMLOCK: u32 = 0x90;
pub const VK_LSHIFT: u32 = 0xA0;
pub const VK_RSHIFT: u32 = 0xA1;
pub const VK_LCONTROL: u32 = 0xA2;
pub const VK_RCONTROL: u32 = 0xA3;
pub const VK_LMENU: u32 = 0xA4;
pub const VK_RMENU: u32 = 0xA5;
pub const VK_OEM_1: u32 = 0xBA;
pub const VK_OEM_PLUS: u32 = 0xBB;
pub const VK_OEM_COMMA: u32 = 0xBC;
pub const VK_OEM_MINUS: u32 = 0xBD;
pub const VK_OEM_PERIOD: u32 = 0xBE;
pub const VK_OEM_2: u32 = 0xBF;
pub const VK_OEM_3: u32 = 0xC0;
pub const VK_OEM_4: u32 = 0xDB;
pub const VK_OEM_5: u32 = 0xDC;
pub const VK_OEM_6: u32 = 0xDD;
pub const VK_OEM_7: u32 = 0xDE;

const DEFAULT_PROMPT: &str = "";

/// 物理键盘事件来源，用于双通道安全去重。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    LowLevelHook,
    RawInput,
}

/// 离开作用域时自动擦除明文密码字节。
#[derive(Debug)]
pub struct ZeroizingBytes(Vec<u8>);

impl ZeroizingBytes {
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for ZeroizingBytes {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum KeyProcessOutcome {
    /// 状态无视觉变化，无需重绘。
    NoChange,
    /// 输入长度、CapsLock、光标或提示文案发生变化，需要重绘遮罩。
    Redraw,
    /// 用户按下回车并提交了一段非空密码候选，需要异步校验。
    Submit(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayViewModel {
    pub entered_len: usize,
    pub caps_lock: bool,
    pub status_text: String,
    pub is_error_status: bool,
    pub is_verifying: bool,
    pub cursor_visible: bool,
    pub elevated_warning: bool,
    pub clock_time: String,
    pub clock_date: String,
    pub background: LockBackground,
}

#[derive(Debug)]
pub struct UnlockState {
    buffer: Vec<u8>,
    lshift_down: bool,
    rshift_down: bool,
    lctrl_down_at: Option<Instant>,
    rctrl_down_at: Option<Instant>,
    lalt_down_at: Option<Instant>,
    ralt_down_at: Option<Instant>,
    lwin_down_at: Option<Instant>,
    rwin_down_at: Option<Instant>,
    caps_lock: bool,
    caps_key_down: bool,
    num_lock: bool,
    num_key_down: bool,
    /// 进入锁屏瞬间仍被按住的触发热键（如 'L'）及其超时时间，
    /// 在该键物理松开、超时（600ms）或用户按下其他键前忽略其自动连发 KEYDOWN。
    ignore_vk_until_up: Option<(u32, Instant)>,
    last_event: Option<(u32, bool, KeySource, Instant)>,
    consecutive_failures: u32,
    cooldown_until: Option<Instant>,
    status_text: String,
    is_error_status: bool,
    is_verifying: bool,
    cursor_visible: bool,
    elevated_warning: bool,
}

impl UnlockState {
    pub fn new() -> Self {
        Self {
            buffer: Vec::with_capacity(MAX_PASSWORD_LEN),
            lshift_down: false,
            rshift_down: false,
            lctrl_down_at: None,
            rctrl_down_at: None,
            lalt_down_at: None,
            ralt_down_at: None,
            lwin_down_at: None,
            rwin_down_at: None,
            caps_lock: false,
            caps_key_down: false,
            num_lock: true,
            num_key_down: false,
            ignore_vk_until_up: None,
            last_event: None,
            consecutive_failures: 0,
            cooldown_until: None,
            status_text: String::from(DEFAULT_PROMPT),
            is_error_status: false,
            is_verifying: false,
            cursor_visible: true,
            elevated_warning: false,
        }
    }

    /// 进入锁屏态时重置输入与修饰键，仅同步当前的 CapsLock 与 NumLock 初始灯态，
    /// 并记录进入锁屏瞬间仍按着的触发键（避免热键长按连发把字符污染进密码框）。
    pub fn reset_for_lock(
        &mut self,
        initial_caps_lock: bool,
        initial_num_lock: bool,
        held_trigger_vk: Option<u32>,
        elevated_warning: bool,
        now: Instant,
    ) {
        self.clear_buffer();
        self.clear_modifiers();
        self.caps_lock = initial_caps_lock;
        self.caps_key_down = false;
        self.num_lock = initial_num_lock;
        self.num_key_down = false;
        self.ignore_vk_until_up = held_trigger_vk.map(|vk| (vk, now + Duration::from_millis(600)));
        self.last_event = None;
        self.consecutive_failures = 0;
        self.cooldown_until = None;
        self.status_text = String::from(DEFAULT_PROMPT);
        self.is_error_status = false;
        self.is_verifying = false;
        self.cursor_visible = true;
        self.elevated_warning = elevated_warning;
    }

    pub fn clear_on_unlock(&mut self) {
        self.clear_buffer();
        self.clear_modifiers();
        self.last_event = None;
        self.consecutive_failures = 0;
        self.cooldown_until = None;
        self.is_verifying = false;
        self.elevated_warning = false;
    }

    pub fn set_elevated_warning(&mut self, elevated_warning: bool) -> bool {
        if self.elevated_warning == elevated_warning {
            return false;
        }
        self.elevated_warning = elevated_warning;
        true
    }

    /// 定时脉冲（500ms）：清理过期修饰键、更新冷却倒计时并切换输入光标闪烁状态。
    pub fn tick(&mut self, now: Instant, elevated_warning: bool) -> bool {
        self.expire_stale_modifiers(now);
        let mut changed = self.set_elevated_warning(elevated_warning);

        if let Some(until) = self.cooldown_until {
            if now < until {
                changed = true;
            } else {
                self.cooldown_until = None;
                self.status_text = String::from(DEFAULT_PROMPT);
                self.is_error_status = false;
                changed = true;
            }
        }

        if !self.is_verifying {
            self.cursor_visible = !self.cursor_visible;
            changed = true;
        }
        changed
    }

    /// 仅更新物理修饰键状态（用于后台 PBKDF2 校验进行中的极短窗口，防止丢失松键状态但不污染密码缓冲）。
    pub fn sync_modifier_only(&mut self, vk: u32, is_down: bool, source: KeySource, now: Instant) {
        if self.is_cross_source_duplicate(vk, is_down, source, now) {
            return;
        }
        self.expire_stale_modifiers(now);
        self.update_modifier_flag(vk, is_down, now);
    }

    pub fn view_model(&self, now: Instant, background: LockBackground) -> OverlayViewModel {
        let (status_text, is_error_status) = if let Some(until) = self.cooldown_until {
            if now < until {
                let rem = until.saturating_duration_since(now);
                let remain = rem.as_secs() + u64::from(rem.subsec_nanos() > 0);
                (format!("密码多次错误，请 {remain} 秒后重试"), true)
            } else {
                (self.status_text.clone(), self.is_error_status)
            }
        } else {
            (self.status_text.clone(), self.is_error_status)
        };
        let (clock_time, clock_date) = crate::win_util::local_clock_strings();
        OverlayViewModel {
            entered_len: self.buffer.len(),
            caps_lock: self.caps_lock,
            status_text,
            is_error_status,
            is_verifying: self.is_verifying,
            cursor_visible: self.cursor_visible && !self.is_verifying,
            elevated_warning: self.elevated_warning,
            clock_time,
            clock_date,
            background,
        }
    }

    /// 当有物理鼠标触碰时给出轻微提示，不破坏当前正在输入的密码。
    pub fn note_physical_mouse_blocked(&mut self, now: Instant) -> bool {
        if self.is_verifying {
            return false;
        }
        if let Some(until) = self.cooldown_until
            && now < until
        {
            return false;
        }
        let msg = "鼠标已锁定，请直接输入密码解锁";
        if self.status_text == msg && !self.is_error_status {
            return false;
        }
        self.status_text = msg.to_string();
        self.is_error_status = false;
        true
    }

    pub fn record_verification_failure(&mut self, now: Instant) {
        self.clear_buffer();
        self.is_verifying = false;
        self.cursor_visible = true;
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
            self.cooldown_until = Some(now + FAILURE_COOLDOWN);
            self.consecutive_failures = 0;
            self.status_text = format!("密码多次错误，请 {} 秒后重试", FAILURE_COOLDOWN.as_secs());
        } else {
            self.status_text = String::from("密码错误，请重试");
        }
        self.is_error_status = true;
    }

    /// 取出一段自动清零的提交缓冲。
    pub fn wrap_candidate(bytes: Vec<u8>) -> ZeroizingBytes {
        ZeroizingBytes(bytes)
    }

    pub fn handle_physical_key(
        &mut self,
        vk: u32,
        is_down: bool,
        source: KeySource,
        now: Instant,
    ) -> KeyProcessOutcome {
        if self.is_cross_source_duplicate(vk, is_down, source, now) {
            return KeyProcessOutcome::NoChange;
        }
        self.expire_stale_modifiers(now);

        // 0. 忽略进入锁屏瞬间仍按着的触发热键连发，收到物理松开、超时或按下其他键时自动解除
        if let Some((ignored_vk, deadline)) = self.ignore_vk_until_up {
            if now >= deadline {
                self.ignore_vk_until_up = None;
            } else if vk == ignored_vk {
                if !is_down {
                    self.ignore_vk_until_up = None;
                }
                return KeyProcessOutcome::NoChange;
            } else if is_down {
                self.ignore_vk_until_up = None;
            }
        }

        // 1. 维护物理修饰键状态（因为物理按键已被钩子拦截，不能依赖系统 GetKeyState）
        if let Some(outcome) = self.update_modifier_flag(vk, is_down, now) {
            return outcome;
        }

        if !is_down {
            return KeyProcessOutcome::NoChange;
        }

        // 2. 控制键（Backspace / Esc / Enter）绝不受残留 Ctrl/Alt/Win 修饰键阻断
        match vk {
            VK_BACK => {
                if let Some(mut last) = self.buffer.pop() {
                    zeroize_bytes(std::slice::from_mut(&mut last));
                    self.cursor_visible = true;
                    self.reset_prompt_if_not_cooling(now);
                    KeyProcessOutcome::Redraw
                } else {
                    KeyProcessOutcome::NoChange
                }
            }
            VK_ESCAPE => {
                let had_mods =
                    self.any_non_shift_modifier_down() || self.lshift_down || self.rshift_down;
                self.clear_modifiers();
                if !self.buffer.is_empty() || self.is_error_status || had_mods {
                    self.clear_buffer();
                    self.cursor_visible = true;
                    self.reset_prompt_if_not_cooling(now);
                    KeyProcessOutcome::Redraw
                } else {
                    KeyProcessOutcome::NoChange
                }
            }
            VK_RETURN => {
                if let Some(until) = self.cooldown_until {
                    if now < until {
                        return KeyProcessOutcome::Redraw;
                    }
                    self.cooldown_until = None;
                }
                if self.buffer.is_empty() {
                    self.status_text = String::from("请先输入密码");
                    self.is_error_status = false;
                    self.cursor_visible = true;
                    return KeyProcessOutcome::Redraw;
                }
                let candidate = self.buffer.clone();
                self.status_text = String::from("正在验证...");
                self.is_error_status = false;
                self.is_verifying = true;
                KeyProcessOutcome::Submit(candidate)
            }
            _ => {
                // 3. 若正按着 Ctrl / Alt / Win（系统组合键误触），不把普通字母塞入密码框
                if self.any_non_shift_modifier_down() {
                    return KeyProcessOutcome::NoChange;
                }

                let shift = self.lshift_down || self.rshift_down;
                let Some(ch) = translate_vk_to_ascii(vk, shift, self.caps_lock, self.num_lock)
                else {
                    return KeyProcessOutcome::NoChange;
                };
                if self.buffer.len() >= MAX_PASSWORD_LEN {
                    self.status_text =
                        format!("最多输入 {MAX_PASSWORD_LEN} 位，请按 Enter 或 Backspace");
                    self.is_error_status = true;
                    self.cursor_visible = true;
                    return KeyProcessOutcome::Redraw;
                }
                self.buffer.push(ch);
                self.cursor_visible = true;
                self.reset_prompt_if_not_cooling(now);
                KeyProcessOutcome::Redraw
            }
        }
    }

    fn is_cross_source_duplicate(
        &mut self,
        vk: u32,
        is_down: bool,
        source: KeySource,
        now: Instant,
    ) -> bool {
        if let Some((prev_vk, prev_down, prev_source, prev_at)) = self.last_event
            && prev_vk == vk
            && prev_down == is_down
            && prev_source != source
            && now.saturating_duration_since(prev_at) <= CROSS_SOURCE_DEDUP_WINDOW
        {
            return true;
        }
        self.last_event = Some((vk, is_down, source, now));
        false
    }

    fn update_modifier_flag(
        &mut self,
        vk: u32,
        is_down: bool,
        now: Instant,
    ) -> Option<KeyProcessOutcome> {
        let stamp = if is_down { Some(now) } else { None };
        match vk {
            VK_LSHIFT | VK_SHIFT => {
                self.lshift_down = is_down;
                Some(KeyProcessOutcome::NoChange)
            }
            VK_RSHIFT => {
                self.rshift_down = is_down;
                Some(KeyProcessOutcome::NoChange)
            }
            VK_LCONTROL | VK_CONTROL => {
                self.lctrl_down_at = stamp;
                Some(KeyProcessOutcome::NoChange)
            }
            VK_RCONTROL => {
                self.rctrl_down_at = stamp;
                Some(KeyProcessOutcome::NoChange)
            }
            VK_LMENU | VK_MENU => {
                self.lalt_down_at = stamp;
                Some(KeyProcessOutcome::NoChange)
            }
            VK_RMENU => {
                self.ralt_down_at = stamp;
                Some(KeyProcessOutcome::NoChange)
            }
            VK_LWIN => {
                self.lwin_down_at = stamp;
                Some(KeyProcessOutcome::NoChange)
            }
            VK_RWIN => {
                self.rwin_down_at = stamp;
                Some(KeyProcessOutcome::NoChange)
            }
            VK_CAPITAL => {
                if is_down && !self.caps_key_down {
                    self.caps_key_down = true;
                    self.caps_lock = !self.caps_lock;
                    Some(KeyProcessOutcome::Redraw)
                } else {
                    if !is_down {
                        self.caps_key_down = false;
                    }
                    Some(KeyProcessOutcome::NoChange)
                }
            }
            VK_NUMLOCK => {
                if is_down && !self.num_key_down {
                    self.num_key_down = true;
                    self.num_lock = !self.num_lock;
                } else if !is_down {
                    self.num_key_down = false;
                }
                Some(KeyProcessOutcome::NoChange)
            }
            _ => None,
        }
    }

    fn expire_stale_modifiers(&mut self, now: Instant) {
        let clear_if_stale = |slot: &mut Option<Instant>| {
            if let Some(t) = *slot
                && now.saturating_duration_since(t) >= STALE_MODIFIER_TIMEOUT
            {
                *slot = None;
            }
        };
        clear_if_stale(&mut self.lctrl_down_at);
        clear_if_stale(&mut self.rctrl_down_at);
        clear_if_stale(&mut self.lalt_down_at);
        clear_if_stale(&mut self.ralt_down_at);
        clear_if_stale(&mut self.lwin_down_at);
        clear_if_stale(&mut self.rwin_down_at);
    }

    fn clear_modifiers(&mut self) {
        self.lshift_down = false;
        self.rshift_down = false;
        self.lctrl_down_at = None;
        self.rctrl_down_at = None;
        self.lalt_down_at = None;
        self.ralt_down_at = None;
        self.lwin_down_at = None;
        self.rwin_down_at = None;
    }

    fn any_non_shift_modifier_down(&self) -> bool {
        self.lctrl_down_at.is_some()
            || self.rctrl_down_at.is_some()
            || self.lalt_down_at.is_some()
            || self.ralt_down_at.is_some()
            || self.lwin_down_at.is_some()
            || self.rwin_down_at.is_some()
    }

    fn reset_prompt_if_not_cooling(&mut self, now: Instant) {
        if let Some(until) = self.cooldown_until {
            if now < until {
                return;
            }
            self.cooldown_until = None;
        }
        self.status_text = String::from(DEFAULT_PROMPT);
        self.is_error_status = false;
    }

    fn clear_buffer(&mut self) {
        zeroize_bytes(&mut self.buffer);
        self.buffer.clear();
    }
}

impl Drop for UnlockState {
    fn drop(&mut self) {
        self.clear_buffer();
    }
}

/// 将标准 Windows 虚拟键码映射为可打印 ASCII 字符，不依赖中文输入法状态。
pub fn translate_vk_to_ascii(vk: u32, shift: bool, caps_lock: bool, num_lock: bool) -> Option<u8> {
    match vk {
        0x41..=0x5A => {
            let base = vk as u8; // 'A'..='Z'
            let uppercase = shift ^ caps_lock;
            Some(if uppercase { base } else { base + 32 })
        }
        0x30..=0x39 => {
            const SHIFTED_DIGITS: [u8; 10] = *b")!@#$%^&*(";
            let idx = (vk - 0x30) as usize;
            Some(if shift { SHIFTED_DIGITS[idx] } else { vk as u8 })
        }
        VK_SPACE => Some(b' '),
        VK_OEM_1 => Some(if shift { b':' } else { b';' }),
        VK_OEM_PLUS => Some(if shift { b'+' } else { b'=' }),
        VK_OEM_COMMA => Some(if shift { b'<' } else { b',' }),
        VK_OEM_MINUS => Some(if shift { b'_' } else { b'-' }),
        VK_OEM_PERIOD => Some(if shift { b'>' } else { b'.' }),
        VK_OEM_2 => Some(if shift { b'?' } else { b'/' }),
        VK_OEM_3 => Some(if shift { b'~' } else { b'`' }),
        VK_OEM_4 => Some(if shift { b'{' } else { b'[' }),
        VK_OEM_5 => Some(if shift { b'|' } else { b'\\' }),
        VK_OEM_6 => Some(if shift { b'}' } else { b']' }),
        VK_OEM_7 => Some(if shift { b'"' } else { b'\'' }),
        VK_NUMPAD0..=VK_NUMPAD9 => {
            if num_lock && !shift {
                Some(b'0' + (vk - VK_NUMPAD0) as u8)
            } else {
                None
            }
        }
        VK_MULTIPLY => Some(b'*'),
        VK_ADD => Some(b'+'),
        VK_SUBTRACT => Some(b'-'),
        VK_DECIMAL => {
            if num_lock && !shift {
                Some(b'.')
            } else {
                None
            }
        }
        VK_DIVIDE => Some(b'/'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shift_and_capslock_tracking_produces_exact_password() {
        let mut st = UnlockState::new();
        let now = Instant::now();
        let src = KeySource::LowLevelHook;
        st.reset_for_lock(false, true, Some(b'L' as u32), false, now);

        // 触发热键 'L' 在物理松开前的连发必须被忽略
        assert_eq!(
            st.handle_physical_key(b'L' as u32, true, src, now),
            KeyProcessOutcome::NoChange
        );
        assert_eq!(
            st.handle_physical_key(b'L' as u32, false, src, now),
            KeyProcessOutcome::NoChange
        );

        // Shift + 'a' -> 'A'
        st.handle_physical_key(VK_LSHIFT, true, src, now);
        assert_eq!(
            st.handle_physical_key(b'A' as u32, true, src, now),
            KeyProcessOutcome::Redraw
        );
        // Shift + '2' -> '@'
        assert_eq!(
            st.handle_physical_key(b'2' as u32, true, src, now),
            KeyProcessOutcome::Redraw
        );
        st.handle_physical_key(VK_LSHIFT, false, src, now);

        // CapsLock 开启，重复 keydown 不应抖动翻转
        assert_eq!(
            st.handle_physical_key(VK_CAPITAL, true, src, now),
            KeyProcessOutcome::Redraw
        );
        assert_eq!(
            st.handle_physical_key(VK_CAPITAL, true, src, now),
            KeyProcessOutcome::NoChange
        );
        st.handle_physical_key(VK_CAPITAL, false, src, now);

        // CapsLock + 'b' -> 'B'
        st.handle_physical_key(b'B' as u32, true, src, now);
        // CapsLock + Shift + 'c' -> 'c'
        st.handle_physical_key(VK_RSHIFT, true, src, now);
        st.handle_physical_key(b'C' as u32, true, src, now);
        st.handle_physical_key(VK_RSHIFT, false, src, now);

        // 小键盘 '7' -> '7'
        st.handle_physical_key(VK_NUMPAD0 + 7, true, src, now);

        // Ctrl+R 误触不应进入缓冲
        st.handle_physical_key(VK_LCONTROL, true, src, now);
        assert_eq!(
            st.handle_physical_key(b'R' as u32, true, src, now),
            KeyProcessOutcome::NoChange
        );
        st.handle_physical_key(VK_LCONTROL, false, src, now);

        // Backspace + 重新输 '9'
        st.handle_physical_key(VK_BACK, true, src, now);
        st.handle_physical_key(b'9' as u32, true, src, now);

        let submit = st.handle_physical_key(VK_RETURN, true, src, now);
        assert_eq!(submit, KeyProcessOutcome::Submit(b"A@Bc9".to_vec()));
    }

    #[test]
    fn failure_cooldown_and_escape_behavior() {
        let mut st = UnlockState::new();
        let t0 = Instant::now();
        let src = KeySource::LowLevelHook;
        st.reset_for_lock(false, true, None, false, t0);

        // 空提交不触发 Submit
        assert_eq!(
            st.handle_physical_key(VK_RETURN, true, src, t0),
            KeyProcessOutcome::Redraw
        );

        for _ in 0..MAX_CONSECUTIVE_FAILURES {
            st.record_verification_failure(t0);
        }
        // 冷却期内提交不会触发 Submit
        st.handle_physical_key(b'A' as u32, true, src, t0);
        assert_eq!(
            st.handle_physical_key(VK_RETURN, true, src, t0),
            KeyProcessOutcome::Redraw
        );

        // 冷却结束后可重新提交
        let t1 = t0 + FAILURE_COOLDOWN + Duration::from_millis(10);
        assert_eq!(
            st.handle_physical_key(VK_RETURN, true, src, t1),
            KeyProcessOutcome::Submit(b"a".to_vec())
        );

        // Esc 清空缓冲
        st.handle_physical_key(VK_ESCAPE, true, src, t1);
        assert_eq!(st.view_model(t1, LockBackground::Aurora).entered_len, 0);
    }

    #[test]
    fn cooldown_tick_and_verify_modifier_sync() {
        let mut st = UnlockState::new();
        let t0 = Instant::now();
        let src = KeySource::LowLevelHook;
        let bg = LockBackground::Aurora;
        st.reset_for_lock(false, true, None, false, t0);

        // 正常 tick 会翻转光标闪烁状态
        assert!(st.view_model(t0, bg).cursor_visible);
        assert!(st.tick(t0 + Duration::from_millis(500), false));
        assert!(
            !st.view_model(t0 + Duration::from_millis(500), bg)
                .cursor_visible
        );

        for _ in 0..MAX_CONSECUTIVE_FAILURES {
            st.record_verification_failure(t0);
        }
        assert!(st.view_model(t0, bg).status_text.contains("3 秒"));
        assert!(st.tick(t0 + Duration::from_secs(1), false));
        assert!(
            st.view_model(t0 + Duration::from_secs(1), bg)
                .status_text
                .contains("2 秒")
        );
        assert!(
            st.view_model(t0 + Duration::from_millis(2900), bg)
                .status_text
                .contains("1 秒")
        );

        // 冷却到期时 tick 清除冷却并恢复默认文案
        let after = t0 + FAILURE_COOLDOWN + Duration::from_millis(50);
        assert!(st.tick(after, false));
        assert!(!st.view_model(after, bg).is_error_status);

        // 校验进行中同步 Shift 状态后，后续输入能拿到正确大小写
        st.sync_modifier_only(VK_LSHIFT, true, src, after);
        st.handle_physical_key(b'A' as u32, true, src, after);
        st.sync_modifier_only(VK_LSHIFT, false, src, after);
        assert_eq!(
            st.handle_physical_key(VK_RETURN, true, src, after),
            KeyProcessOutcome::Submit(b"A".to_vec())
        );
    }

    #[test]
    fn stale_modifiers_auto_recover_and_never_block_control_keys() {
        let mut st = UnlockState::new();
        let t0 = Instant::now();
        let src = KeySource::LowLevelHook;
        st.reset_for_lock(false, true, None, false, t0);

        // 模拟按 Ctrl+Alt+Del 切到安全桌面后丢失 Ctrl/Alt 的 KEYUP
        st.handle_physical_key(VK_LCONTROL, true, src, t0);
        st.handle_physical_key(VK_LMENU, true, src, t0);

        // 即使修饰键处于残留态，Enter 仍给出响应而非静默无反应
        assert_eq!(
            st.handle_physical_key(VK_RETURN, true, src, t0 + Duration::from_millis(100)),
            KeyProcessOutcome::Redraw
        );

        // 超过超时窗口后，残留 Ctrl/Alt 自动清除，普通按键恢复输入
        let t_after = t0 + STALE_MODIFIER_TIMEOUT + Duration::from_millis(50);
        assert_eq!(
            st.handle_physical_key(b'1' as u32, true, src, t_after),
            KeyProcessOutcome::Redraw
        );

        // 再次模拟卡键后，按 Esc 立即清零修饰键，无需等待超时
        st.handle_physical_key(VK_LCONTROL, true, src, t_after);
        assert_eq!(
            st.handle_physical_key(VK_ESCAPE, true, src, t_after),
            KeyProcessOutcome::Redraw
        );
        assert_eq!(
            st.handle_physical_key(b'2' as u32, true, src, t_after),
            KeyProcessOutcome::Redraw
        );
        assert_eq!(
            st.handle_physical_key(VK_RETURN, true, src, t_after),
            KeyProcessOutcome::Submit(b"2".to_vec())
        );
    }

    #[test]
    fn cross_source_dedup_prevents_double_typing_but_allows_same_source_repeats() {
        let mut st = UnlockState::new();
        let t0 = Instant::now();
        st.reset_for_lock(false, true, None, false, t0);

        // 同一物理按键若同时由 LL 钩子和 RawInput 在 10ms 内到达，只记一次
        assert_eq!(
            st.handle_physical_key(b'A' as u32, true, KeySource::LowLevelHook, t0),
            KeyProcessOutcome::Redraw
        );
        assert_eq!(
            st.handle_physical_key(
                b'A' as u32,
                true,
                KeySource::RawInput,
                t0 + Duration::from_millis(5)
            ),
            KeyProcessOutcome::NoChange
        );

        // 同源连打同一个字符（如密码 "aa"）必须完整保留
        assert_eq!(
            st.handle_physical_key(
                b'A' as u32,
                false,
                KeySource::LowLevelHook,
                t0 + Duration::from_millis(12)
            ),
            KeyProcessOutcome::NoChange
        );
        assert_eq!(
            st.handle_physical_key(
                b'A' as u32,
                true,
                KeySource::LowLevelHook,
                t0 + Duration::from_millis(18)
            ),
            KeyProcessOutcome::Redraw
        );

        // 当 LL 钩子失效仅 RawInput 工作时，RawInput 能独立完成输入和提交
        assert_eq!(
            st.handle_physical_key(
                b'9' as u32,
                true,
                KeySource::RawInput,
                t0 + Duration::from_millis(50)
            ),
            KeyProcessOutcome::Redraw
        );
        assert_eq!(
            st.handle_physical_key(
                VK_RETURN,
                true,
                KeySource::RawInput,
                t0 + Duration::from_millis(80)
            ),
            KeyProcessOutcome::Submit(b"aa9".to_vec())
        );
    }
}
