<div align="center">
  <img src="assets/logo.png" alt="VeilLock Logo" width="96" height="96" />
  <h1>VeilLock（帷幕锁）</h1>
  <p>轻量级 Windows 原生多屏隐私锁屏工具 —— 物理防窥与键鼠拦截，同时让 AI CUA 与远程桌面照常运行</p>

  <p>
    <a href="https://github.com/junxin367/veillock/actions/workflows/release.yml">
      <img src="https://github.com/junxin367/veillock/actions/workflows/release.yml/badge.svg" alt="Release" />
    </a>
    <a href="https://github.com/junxin367/veillock/releases">
      <img src="https://img.shields.io/github/v/release/junxin367/veillock?include_prereleases&label=Release" alt="Latest Release" />
    </a>
    <img src="https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-0078D6" alt="Windows x64" />
    <img src="https://img.shields.io/badge/Rust-Native%20Win32-DEA584" alt="Rust Native Win32" />
  </p>
</div>

**VeilLock** 是一个单文件、零运行时依赖的 Rust 原生 Win32 桌面工具。当你暂时离开电脑时，它会用极简待机时钟覆盖所有物理显示器并屏蔽物理键鼠输入（仅接受盲打密码解锁），同时借助 Windows 截屏排除与硬件输入识别机制，让本机运行的 **AI CUA（如 `cua-driver`）** 与 **向日葵等远程控制工具** 继续正常截屏和模拟键鼠操作。

## 效果预览

### 隐私锁屏界面（物理屏幕视觉效果）

| 深海极光幕（密码输入态） | 暮色山峦（待机态） |
| :---: | :---: |
| ![深海极光幕锁屏界面](assets/screenshots/lock-aurora.png) | ![暮色山峦锁屏界面](assets/screenshots/lock-mountains.png) |

### 主控工作台（深浅主题与安全设置）

| 锁屏总览与 5 套待机时钟外观 | 界面主题（霜雪明净浅色模式） |
| :---: | :---: |
| ![锁屏总览主界面](assets/screenshots/main-overview-dark.png) | ![界面主题浅色模式](assets/screenshots/main-theme-light.png) |

<details>
<summary>查看更多：日常与安全设置（改密、环境自检、防休眠、开机自启与在线检查更新）</summary>

<br />

![安全设置面板](assets/screenshots/main-settings-dark.png)

</details>

## 核心特性

- **视觉防窥、对 AI 与远程透明**：为每块物理显示器（兼容横竖异形多屏与 Per-Monitor V2 DPI）创建独立置顶遮罩并启用 `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`。物理屏幕仅显示待机时钟，AI 截屏与远程画面直接透视底层真实桌面。
- **物理输入拦截、注入事件放行**：独立高优先级钩子线程运行 `WH_KEYBOARD_LL` / `WH_MOUSE_LL` 并叠加 `WM_INPUT` 兜底，阻止物理 `Alt+Tab`、`Win+Tab`、`Win`、`Ctrl+Shift+Esc` 等切窗热键，同时放行 AI 与远程注入事件。
- **内核级 `Ctrl+Alt+Del` 与 `Win+L` 防护**：联动 Windows 企业版/教育版原生 `Client-KeyboardFilter`（`MsKeyboardFilter`）服务，在锁屏瞬间于内核层屏蔽物理系统组合键，解锁、退出或启动自检时自动放行。
- **现代原生工作台与自定义外观**：内置 5 套待机时钟锁屏外观（深海极光幕、静谧星野、暮色山峦、暗影等高线、午夜散景）与 4 套界面主题（曜石暗夜、霜雪明净、翠微石墨、琥珀暖岩），支持跟随 Windows 系统明暗模式。
- **免 UAC 开机自启与配置安全**：基于 Windows 任务计划程序实现高权限静默自启；密码使用 Windows CNG PBKDF2-HMAC-SHA256 加盐派生并原子落盘，同时兼容继承旧版 `%LOCALAPPDATA%\PrivacyCuaLock\config.txt`。
- **一键安装与在线升级**：提供标准 Windows 安装包（支持无缝覆盖升级与静默参数）以及应用内「检查软件更新」功能（基于原生 WinHTTP 与 SHA-256 完整性校验）。

## 安装与升级

### 方式一：使用 Windows 安装程序（推荐）

前往 [GitHub Releases](https://github.com/junxin367/veillock/releases) 下载最新版 `VeilLock-Setup-<version>-x64.exe` 并运行：

- 默认安装到 `C:\Program Files\VeilLock\`，自动注册开始菜单、可选桌面快捷方式、可选免 UAC 开机自启以及 Windows「应用和功能」卸载项。
- **覆盖升级**：直接运行新版安装程序即可，安装程序会自动定位原安装目录、关闭运行中的旧进程、同步更新已开启的开机自启任务路径，并完整保留 `%LOCALAPPDATA%\VeilLock\config.txt` 中的密码与偏好设置。
- **静默安装 / 升级**：支持标准 NSIS 静默参数：
  ```powershell
  .\VeilLock-Setup-0.2.0-x64.exe /S
  ```

### 方式二：应用内一键检查更新

打开 VeilLock 主界面 → **安全设置** → **检查软件更新**（或右键系统托盘图标 → **检查更新...**）：

1. 自动通过原生 WinHTTP 查询 GitHub Releases 最新版本；
2. 若存在新版本，展示更新说明并支持一键后台下载官方安装包；
3. 若该版本附带 `SHA256SUMS.txt`，自动校验安装包 SHA-256 哈希，校验通过后自动退出旧实例并拉起覆盖升级程序，升级完成后自动重启 VeilLock。

### 方式三：免安装便携版

从 [GitHub Releases](https://github.com/junxin367/veillock/releases) 下载 `VeilLock-<version>-windows-x64-portable.zip`，解压后直接运行 `veillock.exe`。

### 卸载

通过 Windows「设置 → 应用 → 已安装的应用」卸载 **VeilLock（帷幕锁）**，或运行安装目录下的 `uninstall.exe`。卸载时会自动停止运行中的进程并清理开机自启计划任务，且默认提示是否保留用户密码配置。

## 快速上手

1. **首次启动与初始化密码**：启动 `VeilLock`（需管理员权限），按提示设置 4~64 位可打印 ASCII 解锁密码（避免锁屏盲打时受中文输入法干扰）。
2. **启用系统按键防护**：在主界面点击「一键开启防护」启用 Windows 原生 `Client-KeyboardFilter` 组件，完成后按提示重启一次电脑即可生效。
3. **进入隐私锁屏**：点击主界面「立即进入隐私锁屏」，或随时按全局快捷键 **`Ctrl + Alt + L`**。
4. **盲打解锁**：锁屏状态下直接输入密码并按 **`Enter`**（`Backspace` 退格、`Esc` 清空并复位修饰键；连续输错 5 次触发 3 秒冷却）。
5. **常驻托盘**：关闭主窗口会自动最小化至系统托盘，双击托盘图标可重新打开主界面。
6. **可选用 `Win+L` 启动 VeilLock 锁屏**：在「安全设置 → 用 Win+L 启动 VeilLock 锁屏」开启后（需系统按键防护已就绪），按 **`Win + L`** 将直接进入 VeilLock 隐私锁屏而不是 Windows 系统锁屏，默认的 **`Ctrl + Alt + L`** 仍可用。运行期间 Windows 开始菜单 / `Ctrl+Alt+Del` 的「锁定」项会临时禁用；关闭该开关、退出软件或卸载后自动恢复原始系统策略。

> [!IMPORTANT]
> 系统内核级 `Ctrl+Alt+Del` / `Win+L` 防护依赖 Windows 企业版或教育版自带的 `Client-KeyboardFilter` 可选功能。首次启用后需重启一次电脑以加载内核驱动。

> [!TIP]
> 你可以在主界面「安全设置 → 运行环境自检」或命令行运行 `veillock.exe --self-test`，现场验证当前 Windows 环境的 `WDA_EXCLUDEFROMCAPTURE` 截屏穿透、鼠标点击穿透与不抢焦点能力。

## 从源码构建与本地打包

### 环境要求

- Windows 10 / 11 (x64)
- Rust stable 工具链（含 `rustfmt`、`clippy` 与 MSVC 构建工具 / Windows SDK `rc.exe`）
- [NSIS 3.x](https://nsis.sourceforge.io/)（仅构建安装程序时需要）

### 开发检查与编译

```powershell
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test -- --nocapture
cargo build --release
```

编译产物位于 `target\release\veillock.exe`。

### 一键构建安装包与便携包

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\build-installer.ps1
```

执行完成后将在 `dist\` 目录产出：

- `VeilLock-Setup-<version>-x64.exe`（Windows 安装/升级包）
- `VeilLock-<version>-windows-x64-portable.zip`（免安装便携包）
- `SHA256SUMS.txt`（所有产物的 SHA-256 校验清单）

> [!NOTE]
> 若已手动执行过 `cargo build --release`，可传入 `-SkipBuild` 参数跳过 Rust 编译直接打包。

## 自动编译与发版流程

仓库配置了发版专用工作流（`.github/workflows/release.yml`），**仅在发布版本时触发自动编译**（推送形如 `v0.1.0` 的语义化版本标签，或在 GitHub Actions 页面手动触发 `workflow_dispatch`）：

1. 校验标签版本与 `Cargo.toml` 中的 `version` 一致；
2. 在 `windows-latest` 上执行 `cargo fmt`、`cargo clippy`、`cargo test`；
3. 自动编译 Release 二进制、构建 NSIS 安装包与便携版 ZIP、生成 `SHA256SUMS.txt` 并发布至 GitHub Releases。

发布新版本的标准步骤：

```powershell
# 1. 更新 Cargo.toml 与 app.manifest 中的版本号并提交代码
# 2. 打标签并推送，自动触发 Release 工作流编译发布
git tag v0.2.0
git push origin v0.2.0
```
