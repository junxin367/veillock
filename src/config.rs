//! 持久化配置读写：加盐哈希密码、防睡眠选项、锁屏背景主题与热键配置，采用临时文件原子替换落盘。

use std::fs;
use std::path::{Path, PathBuf};

use crate::crypto::{
    HASH_LEN, MIN_PBKDF2_ITERATIONS, SALT_LEN, bytes_to_hex, hash_password, hex_to_bytes,
    verify_password,
};

pub const CONFIG_VERSION: u32 = 1;
/// 默认热键：Ctrl (0x0002) | Alt (0x0001) + 'L' (0x4C)
pub const DEFAULT_HOTKEY_MODIFIERS: u32 = 0x0002 | 0x0001;
pub const DEFAULT_HOTKEY_VK: u32 = b'L' as u32;

/// 可选待机时钟锁屏背景主题（对应 standby-clock-compare.html 除流光绸缎外的 5 套方案）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LockBackground {
    Aurora,
    Starfield,
    Mountains,
    Topographic,
    Bokeh,
}

impl LockBackground {
    pub const ALL: [LockBackground; 5] = [
        LockBackground::Aurora,
        LockBackground::Starfield,
        LockBackground::Mountains,
        LockBackground::Topographic,
        LockBackground::Bokeh,
    ];

    pub const fn as_key(self) -> &'static str {
        match self {
            LockBackground::Aurora => "aurora",
            LockBackground::Starfield => "starfield",
            LockBackground::Mountains => "mountains",
            LockBackground::Topographic => "topographic",
            LockBackground::Bokeh => "bokeh",
        }
    }

    pub fn from_key(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "aurora" => Some(LockBackground::Aurora),
            "starfield" => Some(LockBackground::Starfield),
            "mountains" => Some(LockBackground::Mountains),
            "topographic" => Some(LockBackground::Topographic),
            "bokeh" => Some(LockBackground::Bokeh),
            _ => None,
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            LockBackground::Aurora => "深海极光幕",
            LockBackground::Starfield => "静谧星野",
            LockBackground::Mountains => "暮色山峦",
            LockBackground::Topographic => "暗影等高线",
            LockBackground::Bokeh => "午夜散景",
        }
    }

    /// 主题强调色（用于密码框边框与闪烁光标）。
    pub const fn accent_rgb(self) -> (u8, u8, u8) {
        match self {
            LockBackground::Aurora => (52, 211, 153),
            LockBackground::Starfield => (147, 197, 253),
            LockBackground::Mountains => (251, 191, 36),
            LockBackground::Topographic => (226, 232, 240),
            LockBackground::Bokeh => (251, 191, 36),
        }
    }
}

/// 程序主界面与弹窗可选主题（4 套原生精选配色）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AppTheme {
    Dark,
    Light,
    Emerald,
    Dusk,
}

impl AppTheme {
    pub const ALL: [AppTheme; 4] = [
        AppTheme::Dark,
        AppTheme::Light,
        AppTheme::Emerald,
        AppTheme::Dusk,
    ];

    pub const fn as_key(self) -> &'static str {
        match self {
            AppTheme::Dark => "dark",
            AppTheme::Light => "light",
            AppTheme::Emerald => "emerald",
            AppTheme::Dusk => "dusk",
        }
    }

    pub fn from_key(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "dark" => Some(AppTheme::Dark),
            "light" => Some(AppTheme::Light),
            "emerald" => Some(AppTheme::Emerald),
            "dusk" => Some(AppTheme::Dusk),
            _ => None,
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            AppTheme::Dark => "曜石暗夜",
            AppTheme::Light => "霜雪明净",
            AppTheme::Emerald => "翠微石墨",
            AppTheme::Dusk => "琥珀暖岩",
        }
    }

    pub const fn subtitle(self) -> &'static str {
        match self {
            AppTheme::Dark => "深邃炭墨 · 极光钴蓝",
            AppTheme::Light => "浅雾白底 · 清爽护眼",
            AppTheme::Emerald => "石墨青绿 · 低蓝光",
            AppTheme::Dusk => "暖炭岩灰 · 柔光琥珀",
        }
    }

    pub const fn is_light(self) -> bool {
        matches!(self, AppTheme::Light)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppConfig {
    pub iterations: u32,
    pub salt: [u8; SALT_LEN],
    pub hash: [u8; HASH_LEN],
    pub keep_awake_while_locked: bool,
    pub block_cad_on_lock: bool,
    pub lock_background: LockBackground,
    pub app_theme: AppTheme,
    pub follow_system_theme: bool,
    pub hotkey_modifiers: u32,
    pub hotkey_vk: u32,
    /// 是否接管 Windows `Win+L` 来启动 VeilLock 隐私锁屏（默认关闭）。
    pub win_l_takeover_enabled: bool,
    /// 是否启用虚拟屏扩展模式：锁屏时将 MttVDD 虚拟屏设为主屏供远程操作，物理屏作为副屏仅显示时钟与密码 UI（安装与新配置默认开启）。
    pub virtual_display_mode_enabled: bool,
}

/// 解析安装器记录的虚拟屏扩展模式默认开关：未记录或非 `0` 时一律默认开启（`true`）；仅当用户在安装界面显式取消勾选（写 `0`）时为 `false`。
pub const fn resolve_installer_vdd_default(reg_dword: Option<u32>) -> bool {
    !matches!(reg_dword, Some(0))
}

#[cfg(not(test))]
fn query_installer_vdd_default() -> bool {
    use crate::win_util::to_wide;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, REG_DWORD, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };

    let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\VeilLock");
    let name = to_wide("VirtualDisplayModeDefault");
    let mut hkey: HKEY = null_mut();
    if unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    } != ERROR_SUCCESS
    {
        return true;
    }
    let mut vtype = 0u32;
    let mut data = 1u32;
    let mut size = size_of::<u32>() as u32;
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            name.as_ptr(),
            null(),
            &mut vtype,
            (&mut data as *mut u32).cast(),
            &mut size,
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if rc == ERROR_SUCCESS && vtype == REG_DWORD && size == size_of::<u32>() as u32 {
        resolve_installer_vdd_default(Some(data))
    } else {
        true
    }
}

#[cfg(test)]
fn query_installer_vdd_default() -> bool {
    true
}

impl AppConfig {
    pub fn from_new_password(password: &str) -> Result<Self, String> {
        let (salt, hash, iterations) = hash_password(password)?;
        Ok(Self {
            iterations,
            salt,
            hash,
            keep_awake_while_locked: true,
            block_cad_on_lock: true,
            lock_background: LockBackground::Aurora,
            app_theme: AppTheme::Dark,
            follow_system_theme: false,
            hotkey_modifiers: DEFAULT_HOTKEY_MODIFIERS,
            hotkey_vk: DEFAULT_HOTKEY_VK,
            win_l_takeover_enabled: false,
            virtual_display_mode_enabled: query_installer_vdd_default(),
        })
    }

    pub fn update_password(&mut self, new_password: &str) -> Result<(), String> {
        let (salt, hash, iterations) = hash_password(new_password)?;
        self.salt = salt;
        self.hash = hash;
        self.iterations = iterations;
        Ok(())
    }

    pub fn verify_candidate(&self, candidate: &[u8]) -> Result<bool, String> {
        verify_password(candidate, &self.salt, &self.hash, self.iterations)
    }

    pub fn serialize(&self) -> String {
        format!(
            "version={}\niterations={}\nsalt_hex={}\nhash_hex={}\nkeep_awake_while_locked={}\nblock_cad_on_lock={}\nlock_background={}\napp_theme={}\nfollow_system_theme={}\nhotkey_modifiers={}\nhotkey_vk={}\nwin_l_takeover_enabled={}\nvirtual_display_mode_enabled={}\n",
            CONFIG_VERSION,
            self.iterations,
            bytes_to_hex(&self.salt),
            bytes_to_hex(&self.hash),
            if self.keep_awake_while_locked {
                "true"
            } else {
                "false"
            },
            if self.block_cad_on_lock {
                "true"
            } else {
                "false"
            },
            self.lock_background.as_key(),
            self.app_theme.as_key(),
            if self.follow_system_theme {
                "true"
            } else {
                "false"
            },
            self.hotkey_modifiers,
            self.hotkey_vk,
            if self.win_l_takeover_enabled {
                "true"
            } else {
                "false"
            },
            if self.virtual_display_mode_enabled {
                "true"
            } else {
                "false"
            },
        )
    }

    pub fn parse(content: &str) -> Result<Self, String> {
        let mut version: Option<u32> = None;
        let mut iterations: Option<u32> = None;
        let mut salt_vec: Option<Vec<u8>> = None;
        let mut hash_vec: Option<Vec<u8>> = None;
        let mut keep_awake_while_locked = true;
        let mut block_cad_on_lock = true;
        let mut lock_background = LockBackground::Aurora;
        let mut app_theme = AppTheme::Dark;
        let mut follow_system_theme = false;
        let mut hotkey_modifiers = DEFAULT_HOTKEY_MODIFIERS;
        let mut hotkey_vk = DEFAULT_HOTKEY_VK;
        let mut win_l_takeover_enabled = false;
        let mut virtual_display_mode_enabled = false;

        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                return Err(format!("配置行格式无效: {line}"));
            };
            let key = key.trim();
            let value = value.trim();
            match key {
                "version" => {
                    version = Some(
                        value
                            .parse::<u32>()
                            .map_err(|_| "配置 version 不是有效整数".to_string())?,
                    );
                }
                "iterations" => {
                    iterations = Some(
                        value
                            .parse::<u32>()
                            .map_err(|_| "配置 iterations 不是有效整数".to_string())?,
                    );
                }
                "salt_hex" => {
                    salt_vec = Some(hex_to_bytes(value)?);
                }
                "hash_hex" => {
                    hash_vec = Some(hex_to_bytes(value)?);
                }
                "keep_awake_while_locked" => {
                    keep_awake_while_locked = match value {
                        "true" | "1" => true,
                        "false" | "0" => false,
                        _ => return Err("keep_awake_while_locked 必须是 true 或 false".to_string()),
                    };
                }
                "block_cad_on_lock" => {
                    block_cad_on_lock = match value {
                        "true" | "1" => true,
                        "false" | "0" => false,
                        _ => return Err("block_cad_on_lock 必须是 true 或 false".to_string()),
                    };
                }
                "lock_background" => {
                    if let Some(bg) = LockBackground::from_key(value) {
                        lock_background = bg;
                    }
                }
                "app_theme" => {
                    if let Some(theme) = AppTheme::from_key(value) {
                        app_theme = theme;
                    }
                }
                "follow_system_theme" => {
                    follow_system_theme = match value {
                        "true" | "1" => true,
                        "false" | "0" => false,
                        _ => return Err("follow_system_theme 必须是 true 或 false".to_string()),
                    };
                }
                "hotkey_modifiers" => {
                    hotkey_modifiers = value
                        .parse::<u32>()
                        .map_err(|_| "hotkey_modifiers 不是有效整数".to_string())?;
                }
                "hotkey_vk" => {
                    hotkey_vk = value
                        .parse::<u32>()
                        .map_err(|_| "hotkey_vk 不是有效整数".to_string())?;
                }
                "win_l_takeover_enabled" => {
                    win_l_takeover_enabled = match value {
                        "true" | "1" => true,
                        "false" | "0" => false,
                        _ => return Err("win_l_takeover_enabled 必须是 true 或 false".to_string()),
                    };
                }
                "virtual_display_mode_enabled" => {
                    virtual_display_mode_enabled = match value {
                        "true" | "1" => true,
                        "false" | "0" => false,
                        _ => {
                            return Err(
                                "virtual_display_mode_enabled 必须是 true 或 false".to_string()
                            );
                        }
                    };
                }
                _ => {
                    // 忽略未来扩展字段，保持前向兼容
                }
            }
        }

        if version != Some(CONFIG_VERSION) {
            return Err("配置文件版本不受支持或缺失".to_string());
        }
        let iterations = iterations.ok_or_else(|| "配置缺失 iterations".to_string())?;
        if iterations < MIN_PBKDF2_ITERATIONS {
            return Err("配置中的 PBKDF2 迭代次数低于安全下限".to_string());
        }
        let salt_bytes = salt_vec.ok_or_else(|| "配置缺失 salt_hex".to_string())?;
        let hash_bytes = hash_vec.ok_or_else(|| "配置缺失 hash_hex".to_string())?;
        let salt: [u8; SALT_LEN] = salt_bytes
            .try_into()
            .map_err(|_| "salt_hex 长度不是 16 字节".to_string())?;
        let hash: [u8; HASH_LEN] = hash_bytes
            .try_into()
            .map_err(|_| "hash_hex 长度不是 32 字节".to_string())?;

        if hotkey_vk == 0 || hotkey_vk > 0xFE {
            return Err("hotkey_vk 超出有效虚拟键码范围".to_string());
        }

        Ok(Self {
            iterations,
            salt,
            hash,
            keep_awake_while_locked,
            block_cad_on_lock,
            lock_background,
            app_theme,
            follow_system_theme,
            hotkey_modifiers,
            hotkey_vk,
            win_l_takeover_enabled,
            virtual_display_mode_enabled,
        })
    }
}

pub fn default_config_path() -> Result<PathBuf, String> {
    if let Ok(custom) =
        std::env::var("VEILLOCK_CONFIG").or_else(|_| std::env::var("PRIVACY_CUA_LOCK_CONFIG"))
    {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| "环境变量 LOCALAPPDATA 不可用".to_string())?;
    Ok(PathBuf::from(local_app_data)
        .join("VeilLock")
        .join("config.txt"))
}

/// 旧版 Privacy CUA Lock 配置文件路径，用于改名后自动无损继承旧密码与配置。
pub fn legacy_config_path() -> Option<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")?;
    Some(
        PathBuf::from(local_app_data)
            .join("PrivacyCuaLock")
            .join("config.txt"),
    )
}

pub fn load_config(path: &Path) -> Result<Option<AppConfig>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let content = fs::read_to_string(path).map_err(|e| format!("读取配置文件失败: {e}"))?;
    let parsed = AppConfig::parse(&content)?;
    Ok(Some(parsed))
}

/// 优先加载新版配置；若新版尚不存在但旧版配置存在，则自动继承并迁移写入新版路径（保留旧文件不删）。
pub fn load_or_migrate_config(
    primary_path: &Path,
    legacy_path: Option<&Path>,
) -> Result<Option<AppConfig>, String> {
    if let Some(cfg) = load_config(primary_path)? {
        return Ok(Some(cfg));
    }
    if let Some(old_path) = legacy_path
        && old_path != primary_path
        && let Some(migrated) = load_config(old_path)?
    {
        let _ = save_config(primary_path, &migrated);
        return Ok(Some(migrated));
    }
    Ok(None)
}

/// 原子写入配置文件：先写同目录 `.tmp`，再替换目标文件，防止中途掉电损坏。
pub fn save_config(path: &Path, config: &AppConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建配置目录失败: {e}"))?;
    }
    let tmp_path = path.with_extension("txt.tmp");
    fs::write(&tmp_path, config.serialize()).map_err(|e| format!("写入临时配置文件失败: {e}"))?;
    if path.exists() {
        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("替换配置文件失败: {err}"));
        }
    } else if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("保存配置文件失败: {err}"));
    }
    Ok(())
}

/// 若配置文件已存在，则原子更新其中的 `virtual_display_mode_enabled` 开关（供安装程序 `--setup-vdd` 联动使用）。
pub fn set_config_virtual_display_mode_if_exists(
    path: &Path,
    enabled: bool,
) -> Result<bool, String> {
    let Some(mut cfg) = load_config(path)? else {
        return Ok(false);
    };
    if cfg.virtual_display_mode_enabled != enabled {
        cfg.virtual_display_mode_enabled = enabled;
        save_config(path, &cfg)?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_serialize_parse_and_atomic_save() {
        let mut cfg = AppConfig::from_new_password("Test#2026").unwrap();
        cfg.lock_background = LockBackground::Mountains;
        let text = cfg.serialize();
        let parsed = AppConfig::parse(&text).unwrap();
        assert_eq!(cfg, parsed);
        assert_eq!(parsed.lock_background, LockBackground::Mountains);
        assert!(parsed.verify_candidate(b"Test#2026").unwrap());

        let temp_dir =
            std::env::temp_dir().join(format!("privacy_cua_lock_cfg_test_{}", std::process::id()));
        let cfg_path = temp_dir.join("config.txt");
        save_config(&cfg_path, &cfg).unwrap();
        let loaded = load_config(&cfg_path)
            .unwrap()
            .expect("config should exist");
        assert_eq!(loaded, cfg);

        // 覆盖保存测试（含切换背景与主题）
        let mut cfg2 = loaded;
        cfg2.update_password("NewPass!99").unwrap();
        cfg2.keep_awake_while_locked = false;
        cfg2.lock_background = LockBackground::Bokeh;
        cfg2.app_theme = AppTheme::Emerald;
        cfg2.follow_system_theme = true;
        save_config(&cfg_path, &cfg2).unwrap();
        let loaded2 = load_config(&cfg_path).unwrap().unwrap();
        assert_eq!(loaded2, cfg2);
        assert!(loaded2.verify_candidate(b"NewPass!99").unwrap());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn app_theme_roundtrip_and_missing_fields_fallback_to_defaults() {
        for theme in AppTheme::ALL {
            assert_eq!(AppTheme::from_key(theme.as_key()), Some(theme));
            assert!(!theme.display_name().is_empty());
            assert!(!theme.subtitle().is_empty());
        }
        assert_eq!(AppTheme::from_key("invalid"), None);

        let cfg = AppConfig::from_new_password("Theme#2026").unwrap();
        let legacy_text: String = cfg
            .serialize()
            .lines()
            .filter(|l| !l.starts_with("app_theme=") && !l.starts_with("follow_system_theme="))
            .map(|l| format!("{l}\n"))
            .collect();
        let parsed = AppConfig::parse(&legacy_text).unwrap();
        assert_eq!(parsed.app_theme, AppTheme::Dark);
        assert!(!parsed.follow_system_theme);
    }

    #[test]
    fn win_l_takeover_roundtrip_and_missing_field_defaults_to_disabled() {
        let mut cfg = AppConfig::from_new_password("WinL#2026").unwrap();
        assert!(!cfg.win_l_takeover_enabled);
        cfg.win_l_takeover_enabled = true;
        let parsed = AppConfig::parse(&cfg.serialize()).unwrap();
        assert!(parsed.win_l_takeover_enabled);
        assert_eq!(parsed, cfg);

        let legacy_text: String = cfg
            .serialize()
            .lines()
            .filter(|l| !l.starts_with("win_l_takeover_enabled="))
            .map(|l| format!("{l}\n"))
            .collect();
        assert!(
            !AppConfig::parse(&legacy_text)
                .unwrap()
                .win_l_takeover_enabled
        );
        assert!(
            AppConfig::parse(&format!("{legacy_text}win_l_takeover_enabled=invalid\n")).is_err()
        );
    }

    #[test]
    fn virtual_display_mode_defaults_enabled_and_roundtrips_cleanly() {
        assert!(resolve_installer_vdd_default(None));
        assert!(resolve_installer_vdd_default(Some(1)));
        assert!(!resolve_installer_vdd_default(Some(0)));

        let mut cfg = AppConfig::from_new_password("Vdd#2026").unwrap();
        assert!(cfg.virtual_display_mode_enabled);
        let parsed_on = AppConfig::parse(&cfg.serialize()).unwrap();
        assert!(parsed_on.virtual_display_mode_enabled);
        assert_eq!(parsed_on, cfg);

        cfg.virtual_display_mode_enabled = false;
        let parsed_off = AppConfig::parse(&cfg.serialize()).unwrap();
        assert!(!parsed_off.virtual_display_mode_enabled);
        assert_eq!(parsed_off, cfg);

        let legacy_text: String = cfg
            .serialize()
            .lines()
            .filter(|l| !l.starts_with("virtual_display_mode_enabled="))
            .map(|l| format!("{l}\n"))
            .collect();
        assert!(
            !AppConfig::parse(&legacy_text)
                .unwrap()
                .virtual_display_mode_enabled
        );
        assert!(
            AppConfig::parse(&format!(
                "{legacy_text}virtual_display_mode_enabled=invalid\n"
            ))
            .is_err()
        );
    }

    #[test]
    fn lock_background_roundtrip_and_legacy_fallback() {
        for bg in LockBackground::ALL {
            assert_eq!(LockBackground::from_key(bg.as_key()), Some(bg));
            assert!(!bg.display_name().is_empty());
        }
        assert_eq!(LockBackground::from_key("silk"), None);
        assert_eq!(LockBackground::from_key("unknown"), None);
    }

    #[test]
    fn migrates_legacy_config_without_deleting_old_file() {
        let base =
            std::env::temp_dir().join(format!("veillock_migrate_test_{}", std::process::id()));
        let legacy_path = base.join("PrivacyCuaLock").join("config.txt");
        let new_path = base.join("VeilLock").join("config.txt");

        let mut old_cfg = AppConfig::from_new_password("Legacy#2026").unwrap();
        old_cfg.lock_background = LockBackground::Starfield;
        save_config(&legacy_path, &old_cfg).unwrap();

        let loaded = load_or_migrate_config(&new_path, Some(&legacy_path))
            .unwrap()
            .expect("should inherit legacy config");
        assert_eq!(loaded, old_cfg);
        assert!(loaded.verify_candidate(b"Legacy#2026").unwrap());
        assert!(new_path.exists());
        assert!(legacy_path.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn corrupted_config_must_fail_safely() {
        assert!(AppConfig::parse("").is_err());
        assert!(AppConfig::parse("version=1\niterations=10\nsalt_hex=aa\nhash_hex=bb\n").is_err());
        assert!(AppConfig::parse("broken_line_without_equals").is_err());
    }
}
