//! VeilLock 界面主题调色板与 Windows 系统明暗模式同步检测。
//! - 提供 4 套精选原生配色：曜石暗夜 / 霜雪明净 / 翠微石墨 / 琥珀暖岩；
//! - 支持「跟随 Windows 系统明暗自动切换」（毫秒级读取注册表 `AppsUseLightTheme`）。

use std::ptr::null_mut;
use std::sync::atomic::{AtomicU8, Ordering};

use windows_sys::Win32::Foundation::COLORREF;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};

use crate::config::AppTheme;
use crate::win_util::to_wide;

pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

#[derive(Clone, Copy, Debug)]
pub struct ThemePalette {
    pub is_light: bool,
    pub win_bg: COLORREF,
    pub glow_top: (u8, u8, u8),
    pub glow_bot: (u8, u8, u8),
    pub sidebar_bg: COLORREF,
    pub surface: COLORREF,
    pub surface_2: COLORREF,
    pub surface_hover: COLORREF,
    pub surface_press: COLORREF,
    pub border: COLORREF,
    pub border_hover: COLORREF,
    pub divider: COLORREF,
    pub text: COLORREF,
    pub subtext: COLORREF,
    pub muted: COLORREF,
    pub accent_left: (u8, u8, u8),
    pub accent_right: (u8, u8, u8),
    pub accent_hover_left: (u8, u8, u8),
    pub accent_hover_right: (u8, u8, u8),
    pub accent_press_left: (u8, u8, u8),
    pub accent_press_right: (u8, u8, u8),
    pub accent_border: COLORREF,
    pub accent_soft_bg: COLORREF,
    pub accent_soft_text: COLORREF,
    pub keycap_bg: COLORREF,
    pub keycap_bd: COLORREF,
    pub keycap_text: COLORREF,
    pub ok_bg: COLORREF,
    pub ok_bd: COLORREF,
    pub ok_text: COLORREF,
    pub ok_dot: COLORREF,
    pub warn_bg: COLORREF,
    pub warn_bd: COLORREF,
    pub warn_text: COLORREF,
    pub warn_dot: COLORREF,
    pub init_card_bg: COLORREF,
    pub init_card_bd: COLORREF,
    pub warn_card_bg: COLORREF,
    pub toggle_on_bg: COLORREF,
    pub toggle_on_bd: COLORREF,
    pub toggle_off_bg: COLORREF,
    pub toggle_off_bd: COLORREF,
    pub toggle_knob: COLORREF,
    pub exit_bg: COLORREF,
    pub exit_bd: COLORREF,
    pub exit_text: COLORREF,
    pub exit_hover_bg: COLORREF,
    pub exit_hover_bd: COLORREF,
    pub exit_hover_text: COLORREF,
    pub exit_press_bg: COLORREF,
    pub exit_press_bd: COLORREF,
    pub exit_press_text: COLORREF,
    pub input_bg: COLORREF,
    pub input_bd: COLORREF,
    pub input_focus_bd: COLORREF,
    pub secondary_btn_bg: COLORREF,
    pub secondary_btn_bd: COLORREF,
    pub secondary_btn_hover_bg: COLORREF,
    pub secondary_btn_text: COLORREF,
}

impl ThemePalette {
    pub const fn for_theme(theme: AppTheme) -> Self {
        match theme {
            AppTheme::Dark => Self {
                is_light: false,
                win_bg: rgb(11, 15, 25),
                glow_top: (18, 28, 48),
                glow_bot: (11, 15, 25),
                sidebar_bg: rgb(14, 20, 34),
                surface: rgb(18, 24, 38),
                surface_2: rgb(24, 32, 50),
                surface_hover: rgb(26, 36, 56),
                surface_press: rgb(32, 44, 66),
                border: rgb(33, 45, 66),
                border_hover: rgb(56, 76, 108),
                divider: rgb(28, 38, 56),
                text: rgb(241, 245, 249),
                subtext: rgb(139, 155, 180),
                muted: rgb(100, 116, 139),
                accent_left: (37, 99, 235),
                accent_right: (2, 132, 199),
                accent_hover_left: (59, 130, 246),
                accent_hover_right: (14, 165, 233),
                accent_press_left: (29, 78, 216),
                accent_press_right: (3, 105, 161),
                accent_border: rgb(96, 165, 250),
                accent_soft_bg: rgb(20, 38, 70),
                accent_soft_text: rgb(125, 211, 252),
                keycap_bg: rgb(12, 74, 138),
                keycap_bd: rgb(108, 198, 250),
                keycap_text: rgb(224, 242, 254),
                ok_bg: rgb(11, 37, 32),
                ok_bd: rgb(23, 94, 76),
                ok_text: rgb(110, 231, 183),
                ok_dot: rgb(52, 211, 153),
                warn_bg: rgb(42, 30, 13),
                warn_bd: rgb(124, 86, 26),
                warn_text: rgb(252, 211, 77),
                warn_dot: rgb(245, 158, 11),
                init_card_bg: rgb(22, 27, 44),
                init_card_bd: rgb(57, 78, 122),
                warn_card_bg: rgb(28, 24, 18),
                toggle_on_bg: rgb(37, 99, 235),
                toggle_on_bd: rgb(96, 165, 250),
                toggle_off_bg: rgb(39, 50, 68),
                toggle_off_bd: rgb(59, 75, 102),
                toggle_knob: rgb(248, 250, 252),
                exit_bg: rgb(19, 26, 41),
                exit_bd: rgb(40, 53, 77),
                exit_text: rgb(159, 176, 202),
                exit_hover_bg: rgb(59, 20, 28),
                exit_hover_bd: rgb(185, 68, 76),
                exit_hover_text: rgb(252, 165, 165),
                exit_press_bg: rgb(112, 26, 32),
                exit_press_bd: rgb(248, 113, 113),
                exit_press_text: rgb(254, 226, 226),
                input_bg: rgb(9, 14, 26),
                input_bd: rgb(40, 54, 78),
                input_focus_bd: rgb(56, 189, 248),
                secondary_btn_bg: rgb(23, 32, 48),
                secondary_btn_bd: rgb(51, 65, 88),
                secondary_btn_hover_bg: rgb(32, 44, 66),
                secondary_btn_text: rgb(203, 213, 225),
            },
            AppTheme::Light => Self {
                is_light: true,
                win_bg: rgb(243, 246, 251),
                glow_top: (232, 239, 250),
                glow_bot: (243, 246, 251),
                sidebar_bg: rgb(234, 240, 248),
                surface: rgb(255, 255, 255),
                surface_2: rgb(247, 250, 253),
                surface_hover: rgb(238, 244, 252),
                surface_press: rgb(226, 236, 249),
                border: rgb(216, 226, 240),
                border_hover: rgb(176, 194, 220),
                divider: rgb(230, 236, 245),
                text: rgb(15, 23, 42),
                subtext: rgb(71, 85, 105),
                muted: rgb(100, 116, 139),
                accent_left: (37, 99, 235),
                accent_right: (2, 132, 199),
                accent_hover_left: (59, 130, 246),
                accent_hover_right: (14, 165, 233),
                accent_press_left: (29, 78, 216),
                accent_press_right: (3, 105, 161),
                accent_border: rgb(59, 130, 246),
                accent_soft_bg: rgb(219, 234, 254),
                accent_soft_text: rgb(29, 78, 216),
                keycap_bg: rgb(30, 108, 196),
                keycap_bd: rgb(147, 213, 255),
                keycap_text: rgb(255, 255, 255),
                ok_bg: rgb(231, 248, 241),
                ok_bd: rgb(152, 224, 194),
                ok_text: rgb(4, 120, 87),
                ok_dot: rgb(16, 185, 129),
                warn_bg: rgb(254, 246, 228),
                warn_bd: rgb(240, 204, 132),
                warn_text: rgb(180, 83, 9),
                warn_dot: rgb(245, 158, 11),
                init_card_bg: rgb(237, 244, 255),
                init_card_bd: rgb(184, 208, 248),
                warn_card_bg: rgb(255, 249, 236),
                toggle_on_bg: rgb(37, 99, 235),
                toggle_on_bd: rgb(59, 130, 246),
                toggle_off_bg: rgb(203, 213, 225),
                toggle_off_bd: rgb(182, 195, 212),
                toggle_knob: rgb(255, 255, 255),
                exit_bg: rgb(255, 255, 255),
                exit_bd: rgb(210, 220, 235),
                exit_text: rgb(71, 85, 105),
                exit_hover_bg: rgb(254, 242, 242),
                exit_hover_bd: rgb(252, 165, 165),
                exit_hover_text: rgb(220, 38, 38),
                exit_press_bg: rgb(254, 226, 226),
                exit_press_bd: rgb(239, 68, 68),
                exit_press_text: rgb(185, 28, 28),
                input_bg: rgb(255, 255, 255),
                input_bd: rgb(203, 213, 225),
                input_focus_bd: rgb(37, 99, 235),
                secondary_btn_bg: rgb(255, 255, 255),
                secondary_btn_bd: rgb(203, 213, 225),
                secondary_btn_hover_bg: rgb(241, 245, 249),
                secondary_btn_text: rgb(51, 65, 85),
            },
            AppTheme::Emerald => Self {
                is_light: false,
                win_bg: rgb(10, 17, 16),
                glow_top: (16, 36, 32),
                glow_bot: (10, 17, 16),
                sidebar_bg: rgb(13, 22, 20),
                surface: rgb(17, 27, 25),
                surface_2: rgb(22, 36, 33),
                surface_hover: rgb(26, 43, 39),
                surface_press: rgb(32, 52, 47),
                border: rgb(30, 51, 46),
                border_hover: rgb(46, 80, 72),
                divider: rgb(25, 43, 39),
                text: rgb(236, 253, 245),
                subtext: rgb(134, 167, 159),
                muted: rgb(92, 124, 117),
                accent_left: (5, 150, 105),
                accent_right: (13, 148, 136),
                accent_hover_left: (16, 185, 129),
                accent_hover_right: (20, 184, 166),
                accent_press_left: (4, 120, 87),
                accent_press_right: (15, 118, 110),
                accent_border: rgb(52, 211, 153),
                accent_soft_bg: rgb(15, 45, 38),
                accent_soft_text: rgb(110, 231, 183),
                keycap_bg: rgb(6, 78, 64),
                keycap_bd: rgb(110, 231, 183),
                keycap_text: rgb(209, 250, 229),
                ok_bg: rgb(11, 41, 34),
                ok_bd: rgb(25, 104, 85),
                ok_text: rgb(110, 231, 183),
                ok_dot: rgb(52, 211, 153),
                warn_bg: rgb(40, 32, 15),
                warn_bd: rgb(115, 84, 28),
                warn_text: rgb(252, 211, 77),
                warn_dot: rgb(245, 158, 11),
                init_card_bg: rgb(18, 35, 32),
                init_card_bd: rgb(36, 87, 74),
                warn_card_bg: rgb(28, 26, 19),
                toggle_on_bg: rgb(5, 150, 105),
                toggle_on_bd: rgb(52, 211, 153),
                toggle_off_bg: rgb(34, 52, 48),
                toggle_off_bd: rgb(49, 75, 69),
                toggle_knob: rgb(240, 253, 244),
                exit_bg: rgb(17, 28, 26),
                exit_bd: rgb(33, 55, 50),
                exit_text: rgb(143, 176, 168),
                exit_hover_bg: rgb(56, 23, 28),
                exit_hover_bd: rgb(185, 68, 76),
                exit_hover_text: rgb(252, 165, 165),
                exit_press_bg: rgb(110, 28, 34),
                exit_press_bd: rgb(248, 113, 113),
                exit_press_text: rgb(254, 226, 226),
                input_bg: rgb(8, 15, 14),
                input_bd: rgb(33, 55, 50),
                input_focus_bd: rgb(52, 211, 153),
                secondary_btn_bg: rgb(20, 33, 30),
                secondary_btn_bd: rgb(40, 66, 60),
                secondary_btn_hover_bg: rgb(28, 46, 42),
                secondary_btn_text: rgb(196, 226, 218),
            },
            AppTheme::Dusk => Self {
                is_light: false,
                win_bg: rgb(19, 17, 16),
                glow_top: (36, 29, 23),
                glow_bot: (19, 17, 16),
                sidebar_bg: rgb(22, 19, 17),
                surface: rgb(27, 24, 22),
                surface_2: rgb(34, 30, 27),
                surface_hover: rgb(41, 36, 32),
                surface_press: rgb(50, 43, 38),
                border: rgb(48, 41, 36),
                border_hover: rgb(76, 64, 55),
                divider: rgb(39, 33, 29),
                text: rgb(250, 246, 242),
                subtext: rgb(168, 155, 145),
                muted: rgb(120, 109, 100),
                accent_left: (217, 119, 6),
                accent_right: (234, 88, 12),
                accent_hover_left: (245, 158, 11),
                accent_hover_right: (249, 115, 22),
                accent_press_left: (180, 83, 9),
                accent_press_right: (194, 65, 12),
                accent_border: rgb(251, 191, 36),
                accent_soft_bg: rgb(52, 36, 18),
                accent_soft_text: rgb(252, 211, 77),
                keycap_bg: rgb(120, 52, 10),
                keycap_bd: rgb(253, 224, 71),
                keycap_text: rgb(254, 243, 199),
                ok_bg: rgb(22, 38, 29),
                ok_bd: rgb(45, 93, 67),
                ok_text: rgb(134, 239, 172),
                ok_dot: rgb(74, 222, 128),
                warn_bg: rgb(46, 32, 16),
                warn_bd: rgb(133, 83, 26),
                warn_text: rgb(253, 230, 138),
                warn_dot: rgb(245, 158, 11),
                init_card_bg: rgb(34, 28, 24),
                init_card_bd: rgb(94, 68, 41),
                warn_card_bg: rgb(35, 28, 20),
                toggle_on_bg: rgb(217, 119, 6),
                toggle_on_bd: rgb(251, 191, 36),
                toggle_off_bg: rgb(54, 47, 41),
                toggle_off_bd: rgb(78, 68, 60),
                toggle_knob: rgb(255, 251, 235),
                exit_bg: rgb(29, 25, 23),
                exit_bd: rgb(53, 45, 40),
                exit_text: rgb(178, 165, 155),
                exit_hover_bg: rgb(61, 24, 26),
                exit_hover_bd: rgb(194, 75, 75),
                exit_hover_text: rgb(252, 165, 165),
                exit_press_bg: rgb(115, 28, 32),
                exit_press_bd: rgb(248, 113, 113),
                exit_press_text: rgb(254, 226, 226),
                input_bg: rgb(16, 14, 13),
                input_bd: rgb(56, 48, 42),
                input_focus_bd: rgb(251, 191, 36),
                secondary_btn_bg: rgb(34, 29, 26),
                secondary_btn_bd: rgb(64, 55, 48),
                secondary_btn_hover_bg: rgb(46, 39, 34),
                secondary_btn_text: rgb(224, 214, 206),
            },
        }
    }

    /// 主题选卡右侧代表色块（主底色与强调色）。
    pub const fn swatch_colors(theme: AppTheme) -> (COLORREF, COLORREF) {
        match theme {
            AppTheme::Dark => (rgb(15, 23, 42), rgb(37, 99, 235)),
            AppTheme::Light => (rgb(241, 245, 249), rgb(59, 130, 246)),
            AppTheme::Emerald => (rgb(6, 78, 59), rgb(16, 185, 129)),
            AppTheme::Dusk => (rgb(69, 26, 3), rgb(245, 158, 11)),
        }
    }
}

static ACTIVE_UI_THEME: AtomicU8 = AtomicU8::new(0);

/// 更新进程内当前生效的界面主题（供全局自绘提示/自检/确认弹窗同步换肤）。
pub fn set_active_ui_theme(theme: AppTheme) {
    let code = match theme {
        AppTheme::Dark => 0,
        AppTheme::Light => 1,
        AppTheme::Emerald => 2,
        AppTheme::Dusk => 3,
    };
    ACTIVE_UI_THEME.store(code, Ordering::Relaxed);
}

/// 读取进程内当前生效的界面主题。
pub fn active_ui_theme() -> AppTheme {
    match ACTIVE_UI_THEME.load(Ordering::Relaxed) {
        1 => AppTheme::Light,
        2 => AppTheme::Emerald,
        3 => AppTheme::Dusk,
        _ => AppTheme::Dark,
    }
}

/// 检测 Windows 当前应用主题是否为浅色模式（`AppsUseLightTheme == 1`）。
pub fn is_windows_light_theme() -> bool {
    let subkey = to_wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
    let value = to_wide("AppsUseLightTheme");
    let mut data: u32 = 0;
    let mut size: u32 = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut data as *mut u32).cast(),
            &mut size,
        )
    };
    status == 0 && data != 0
}

/// 根据用户选择的主题与「跟随系统明暗」开关解析当前实际生效的主题。
pub fn resolve_effective_theme(selected: AppTheme, follow_system: bool) -> AppTheme {
    resolve_effective_theme_with_system(selected, follow_system, is_windows_light_theme())
}

pub const fn resolve_effective_theme_with_system(
    selected: AppTheme,
    follow_system: bool,
    system_is_light: bool,
) -> AppTheme {
    if !follow_system {
        return selected;
    }
    if system_is_light {
        AppTheme::Light
    } else if selected.is_light() {
        AppTheme::Dark
    } else {
        selected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_theme_respects_follow_system_setting() {
        assert_eq!(
            resolve_effective_theme_with_system(AppTheme::Emerald, false, true),
            AppTheme::Emerald
        );
        assert_eq!(
            resolve_effective_theme_with_system(AppTheme::Emerald, true, true),
            AppTheme::Light
        );
        assert_eq!(
            resolve_effective_theme_with_system(AppTheme::Emerald, true, false),
            AppTheme::Emerald
        );
        assert_eq!(
            resolve_effective_theme_with_system(AppTheme::Light, true, false),
            AppTheme::Dark
        );
    }

    #[test]
    fn every_theme_has_distinct_palette() {
        let dark = ThemePalette::for_theme(AppTheme::Dark);
        let light = ThemePalette::for_theme(AppTheme::Light);
        let emerald = ThemePalette::for_theme(AppTheme::Emerald);
        let dusk = ThemePalette::for_theme(AppTheme::Dusk);
        assert!(!dark.is_light);
        assert!(light.is_light);
        assert_ne!(dark.win_bg, light.win_bg);
        assert_ne!(dark.win_bg, emerald.win_bg);
        assert_ne!(dark.win_bg, dusk.win_bg);
    }
}
