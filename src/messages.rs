//! 应用程序自定义 Win32 消息号常量（统一管理，防止冲突）。

use windows_sys::Win32::UI::WindowsAndMessaging::WM_APP;

/// 系统托盘图标回调消息。
pub const WM_APP_TRAY_ICON: u32 = WM_APP + 1;
/// 低级键盘钩子异步投递给主线程的物理按键事件：wParam = vk，lParam = 1(down)/0(up)。
pub const WM_APP_PHYS_KEY: u32 = WM_APP + 2;
/// 低级鼠标钩子节流后投递的物理鼠标点击/滚轮拦截通知。
pub const WM_APP_PHYS_MOUSE_BLOCKED: u32 = WM_APP + 3;
/// 后台密码哈希验证线程完成后的回执：wParam = 1(匹配)/0(不匹配)/2(异常)，lParam = seq。
pub const WM_APP_VERIFY_RESULT: u32 = WM_APP + 4;
/// 异步请求进入隐私锁定状态：wParam = 触发热键的 vk（菜单触发为 0）。
pub const WM_APP_REQUEST_LOCK: u32 = WM_APP + 5;
/// 遮罩定时器脉冲回调宿主窗口，用于刷新光标闪烁、冷却倒计时与修饰键自愈。
pub const WM_APP_LOCK_TICK: u32 = WM_APP + 6;
/// 显示器热插拔或分辨率变化时通知宿主同步所有显示器遮罩窗口。
pub const WM_APP_DISPLAY_CHANGE: u32 = WM_APP + 7;
/// 主控界面按钮/背景选择/开关操作回调给宿主窗口：wParam = 动作码，lParam = 附加参数。
pub const WM_APP_UI_ACTION: u32 = WM_APP + 8;
/// 后台启用 Windows Keyboard Filter 可选功能完成后回执：lParam = Box<Result<EnableFeatureOutcome, String>> 指针。
pub const WM_APP_KBD_FILTER_ENABLE_DONE: u32 = WM_APP + 9;
/// 后台检查更新完成后回执：lParam = Box<Result<UpdateCheckOutcome, String>> 指针。
pub const WM_APP_UPDATE_CHECK_DONE: u32 = WM_APP + 10;
/// 后台下载更新安装包完成后回执：lParam = Box<Result<DownloadedInstaller, String>> 指针。
pub const WM_APP_UPDATE_DOWNLOAD_DONE: u32 = WM_APP + 11;
/// 锁屏期间检测到系统弹层（开始菜单、日历/通知中心、搜索、快捷设置、Alt+Tab 等）可能显示时触发合并检查。
pub const WM_APP_SHELL_FLYOUT_CHECK: u32 = WM_APP + 12;

pub const UI_ACTION_LOCK_NOW: usize = 1;
pub const UI_ACTION_CHANGE_PASSWORD: usize = 2;
pub const UI_ACTION_SELF_TEST: usize = 3;
pub const UI_ACTION_TOGGLE_KEEP_AWAKE: usize = 4;
pub const UI_ACTION_SELECT_BACKGROUND: usize = 5;
pub const UI_ACTION_TOGGLE_CAD_BLOCK: usize = 6;
pub const UI_ACTION_EXIT: usize = 7;
pub const UI_ACTION_SELECT_THEME: usize = 8;
pub const UI_ACTION_TOGGLE_FOLLOW_SYSTEM_THEME: usize = 9;
pub const UI_ACTION_TOGGLE_AUTOSTART: usize = 10;
pub const UI_ACTION_CHECK_UPDATE: usize = 11;
pub const UI_ACTION_TOGGLE_WIN_L_TAKEOVER: usize = 12;
pub const UI_ACTION_OPEN_REPO: usize = 13;
