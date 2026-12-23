//! 开源虚拟显示器驱动（VirtualDrivers/Virtual-Display-Driver，MttVDD）检测、控制与一键安装模块：
//! - 严格仅匹配 PnP 硬件 ID 含 `Root\MttVDD` 的显示设备，绝不误用向日葵（`OrayIddDriver`）、
//!   GameViewer 或其他第三方虚拟显示器驱动；
//! - 通过官方命名管道 `\\.\pipe\MTTVirtualDisplayPipe` 发送 UTF-16LE 控制指令（`PING`、`SETDISPLAYCOUNT 1`），
//!   并在缺少 `C:\VirtualDisplayDriver\vdd_settings.xml` 时写入安全默认配置；
//! - 一键安装下载 `VirtualDisplayDriver-x64.Driver.Only.zip`（26.12.3）与 `nefcon_v1.21.1.zip`，
//!   严格校验固定 SHA-256 后导出 `mttvdd.cat` 证书至 `Cert:\LocalMachine\TrustedPublisher` 并注册 `Root\MttVDD`。

use std::fs;
use std::path::Path;
use std::process::Command;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_Status, CM_PROB_DISABLED, CR_SUCCESS, DICS_ENABLE, DICS_FLAG_GLOBAL,
    DIF_PROPERTYCHANGE, DIGCF_PRESENT, HDEVINFO, SP_CLASSINSTALL_HEADER, SP_DEVINFO_DATA,
    SP_PROPCHANGE_PARAMS, SPDRP_HARDWAREID, SetupDiCallClassInstaller,
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceRegistryPropertyW, SetupDiSetClassInstallParamsW,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING, ReadFile, WriteFile};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::core::GUID;

use crate::updater::{compute_file_sha256_hex, http_download_to_file};
use crate::win_util::to_wide;

pub const MTT_VDD_VERSION: &str = "26.12.3";
pub const MTT_VDD_PIPE_NAME: &str = r"\\.\pipe\MTTVirtualDisplayPipe";
pub const MTT_VDD_CONF_DIR: &str = r"C:\VirtualDisplayDriver";
pub const MTT_VDD_SETTINGS_FILE: &str = r"C:\VirtualDisplayDriver\vdd_settings.xml";

const MTT_VDD_DRIVER_ZIP_URL: &str = "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/download/26.12.3/VirtualDisplayDriver-x64.Driver.Only.zip";
const MTT_VDD_DRIVER_ZIP_SHA256: &str =
    "9238068c6288e05445381e7bfb111d71e1a554d44f5f9293d5156d181c83c066";
const NEFCON_ZIP_URL: &str =
    "https://github.com/nefarius/nefcon/releases/download/v1.21.1/nefcon_v1.21.1.zip";
const NEFCON_ZIP_SHA256: &str = "28292f4b1417484db6ad23c47ffc18ea99d3de3bdb3bbbe60c8ed11703a3780a";
const MAX_DRIVER_ZIP_BYTES: usize = 32 * 1024 * 1024;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Windows Display Adapter 设备类 GUID：{4D36E968-E325-11CE-BFC1-08002BE10318}
const GUID_DEVCLASS_DISPLAY: GUID = GUID {
    data1: 0x4D36_E968,
    data2: 0xE325,
    data3: 0x11CE,
    data4: [0xBF, 0xC1, 0x08, 0x00, 0x2B, 0xE1, 0x03, 0x18],
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VirtualDisplayDriverStatus {
    NotInstalled,
    InstalledDisabled { instance_id: String },
    InstalledReady { instance_id: String },
}

impl VirtualDisplayDriverStatus {
    pub fn is_installed(&self) -> bool {
        !matches!(self, Self::NotInstalled)
    }
}

/// 判断 PnP Hardware ID 列表（`MULTI_SZ`）是否严格包含 `Root\MttVDD`（兼容 `MttVDD`）。
pub fn hardware_ids_match_mtt_vdd(ids: &[String]) -> bool {
    ids.iter().any(|id| {
        let lower = id.trim().to_ascii_lowercase();
        lower == "root\\mttvdd" || lower == "mttvdd"
    })
}

/// 解析 Windows `REG_MULTI_SZ` UTF-16 字节缓冲为字符串列表。
fn parse_multi_sz_utf16(buf: &[u16]) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (idx, &ch) in buf.iter().enumerate() {
        if ch == 0 {
            if idx > start {
                out.push(String::from_utf16_lossy(&buf[start..idx]));
            } else {
                break;
            }
            start = idx + 1;
        }
    }
    out
}

/// 将 `Root\MttVDD` 的设备实例 ID（如 `ROOT\DISPLAY\0002`）匹配到
/// `DISPLAYCONFIG_ADAPTER_NAME.adapterDevicePath`（如 `\\?\ROOT#DISPLAY#0002#{...}`）。
pub fn instance_id_matches_adapter_path(instance_id: &str, adapter_device_path: &str) -> bool {
    let normalized_id = instance_id.trim().replace('\\', "#").to_ascii_lowercase();
    if normalized_id.is_empty() {
        return false;
    }
    let lower_path = adapter_device_path.trim().to_ascii_lowercase();
    let needle = format!("#{normalized_id}#");
    let alt_needle = format!("\\{normalized_id}#");
    lower_path.contains(&needle) || lower_path.contains(&alt_needle)
}

/// 查询当前本机 `Root\MttVDD` 设备状态与实例 ID。
pub fn query_mtt_vdd_status() -> VirtualDisplayDriverStatus {
    let mut found = find_mtt_vdd_device();
    match found.take() {
        None => VirtualDisplayDriverStatus::NotInstalled,
        Some((instance_id, disabled)) => {
            if disabled {
                VirtualDisplayDriverStatus::InstalledDisabled { instance_id }
            } else {
                VirtualDisplayDriverStatus::InstalledReady { instance_id }
            }
        }
    }
}

/// 返回当前所有 `Root\MttVDD` 设备的 PnP 实例 ID（用于精确定位 `DISPLAYCONFIG` 目标路径）。
pub fn list_mtt_vdd_instance_ids() -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let dev_info =
            SetupDiGetClassDevsW(&GUID_DEVCLASS_DISPLAY, null(), null_mut(), DIGCF_PRESENT);
        if dev_info == -1 || dev_info == 0 {
            return out;
        }

        let mut index = 0u32;
        loop {
            let mut data: SP_DEVINFO_DATA = std::mem::zeroed();
            data.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;
            if SetupDiEnumDeviceInfo(dev_info, index, &mut data) == 0 {
                break;
            }
            index += 1;

            if let Some(hw_ids) = read_device_hardware_ids(dev_info, &mut data)
                && hardware_ids_match_mtt_vdd(&hw_ids)
                && let Some(inst_id) = read_device_instance_id(dev_info, &mut data)
            {
                out.push(inst_id);
            }
        }

        let _ = SetupDiDestroyDeviceInfoList(dev_info);
    }
    out
}

fn find_mtt_vdd_device() -> Option<(String, bool)> {
    unsafe {
        let dev_info =
            SetupDiGetClassDevsW(&GUID_DEVCLASS_DISPLAY, null(), null_mut(), DIGCF_PRESENT);
        if dev_info == -1 || dev_info == 0 {
            return None;
        }

        let mut result = None;
        let mut index = 0u32;
        loop {
            let mut data: SP_DEVINFO_DATA = std::mem::zeroed();
            data.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;
            if SetupDiEnumDeviceInfo(dev_info, index, &mut data) == 0 {
                break;
            }
            index += 1;

            if let Some(hw_ids) = read_device_hardware_ids(dev_info, &mut data)
                && hardware_ids_match_mtt_vdd(&hw_ids)
                && let Some(inst_id) = read_device_instance_id(dev_info, &mut data)
            {
                let mut status = 0u32;
                let mut problem = 0u32;
                let disabled = if CM_Get_DevNode_Status(&mut status, &mut problem, data.DevInst, 0)
                    == CR_SUCCESS
                {
                    problem == CM_PROB_DISABLED
                } else {
                    false
                };
                result = Some((inst_id, disabled));
                break;
            }
        }

        let _ = SetupDiDestroyDeviceInfoList(dev_info);
        result
    }
}

unsafe fn read_device_hardware_ids(
    dev_info: HDEVINFO,
    data: &mut SP_DEVINFO_DATA,
) -> Option<Vec<String>> {
    let mut reg_type = 0u32;
    let mut required_bytes = 0u32;
    unsafe {
        let _ = SetupDiGetDeviceRegistryPropertyW(
            dev_info,
            data,
            SPDRP_HARDWAREID,
            &mut reg_type,
            null_mut(),
            0,
            &mut required_bytes,
        );
    }
    if !(2..=16 * 1024).contains(&required_bytes) {
        return None;
    }
    let words = (required_bytes as usize).div_ceil(2);
    let mut buf = vec![0u16; words];
    let ok = unsafe {
        SetupDiGetDeviceRegistryPropertyW(
            dev_info,
            data,
            SPDRP_HARDWAREID,
            &mut reg_type,
            buf.as_mut_ptr().cast(),
            (buf.len() * 2) as u32,
            &mut required_bytes,
        )
    };
    if ok == 0 {
        return None;
    }
    Some(parse_multi_sz_utf16(&buf))
}

unsafe fn read_device_instance_id(
    dev_info: HDEVINFO,
    data: &mut SP_DEVINFO_DATA,
) -> Option<String> {
    let mut buf = [0u16; 512];
    let mut required = 0u32;
    let ok = unsafe {
        SetupDiGetDeviceInstanceIdW(
            dev_info,
            data,
            buf.as_mut_ptr(),
            buf.len() as u32,
            &mut required,
        )
    };
    if ok == 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    if len == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// 启用已安装的 `Root\MttVDD` 显示器设备。
pub fn enable_mtt_vdd_device() -> Result<(), String> {
    unsafe {
        let dev_info =
            SetupDiGetClassDevsW(&GUID_DEVCLASS_DISPLAY, null(), null_mut(), DIGCF_PRESENT);
        if dev_info == -1 || dev_info == 0 {
            return Err("无法枚举 Windows 显示设备".to_string());
        }

        let mut target_data: Option<SP_DEVINFO_DATA> = None;
        let mut index = 0u32;
        loop {
            let mut data: SP_DEVINFO_DATA = std::mem::zeroed();
            data.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;
            if SetupDiEnumDeviceInfo(dev_info, index, &mut data) == 0 {
                break;
            }
            index += 1;

            if let Some(hw_ids) = read_device_hardware_ids(dev_info, &mut data)
                && hardware_ids_match_mtt_vdd(&hw_ids)
            {
                target_data = Some(data);
                break;
            }
        }

        let Some(data) = target_data else {
            let _ = SetupDiDestroyDeviceInfoList(dev_info);
            return Err("未找到已安装的 MttVDD 虚拟显示器设备".to_string());
        };

        let mut params = SP_PROPCHANGE_PARAMS {
            ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                InstallFunction: DIF_PROPERTYCHANGE,
            },
            StateChange: DICS_ENABLE,
            Scope: DICS_FLAG_GLOBAL,
            HwProfile: 0,
        };
        let set_ok = SetupDiSetClassInstallParamsW(
            dev_info,
            &data,
            (&mut params as *mut SP_PROPCHANGE_PARAMS).cast(),
            size_of::<SP_PROPCHANGE_PARAMS>() as u32,
        );
        let call_ok = if set_ok != 0 {
            SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, dev_info, &data)
        } else {
            0
        };
        let _ = SetupDiDestroyDeviceInfoList(dev_info);
        if call_ok == 0 {
            return Err("启用 MttVDD 虚拟显示器设备失败，请确认具备管理员权限".to_string());
        }
    }
    Ok(())
}

/// 生成包含目标分辨率的默认 `vdd_settings.xml` 内容（仅当本机尚无配置文件时写入）。
pub fn build_default_vdd_settings_xml(target_w: u32, target_h: u32) -> String {
    let mut resolutions = vec![(1920u32, 1080u32), (2560, 1440), (3840, 2160)];
    if target_w >= 640 && target_h >= 480 && !resolutions.contains(&(target_w, target_h)) {
        resolutions.insert(0, (target_w, target_h));
    }
    let mut res_xml = String::new();
    for (w, h) in resolutions {
        res_xml.push_str(&format!(
            "        <resolution>\n            <width>{w}</width>\n            <height>{h}</height>\n            <refresh_rate>60</refresh_rate>\n        </resolution>\n"
        ));
    }
    format!(
        "<?xml version='1.0' encoding='utf-8'?>\n\
<vdd_settings>\n\
    <monitors>\n\
        <count>1</count>\n\
    </monitors>\n\
    <gpu>\n\
        <friendlyname>default</friendlyname>\n\
    </gpu>\n\
    <global>\n\
        <g_refresh_rate>60</g_refresh_rate>\n\
    </global>\n\
    <resolutions>\n\
{res_xml}\
    </resolutions>\n\
    <logging>\n\
        <SendLogsThroughPipe>true</SendLogsThroughPipe>\n\
        <logging>false</logging>\n\
        <debuglogging>false</debuglogging>\n\
    </logging>\n\
    <colour>\n\
        <SDR10bit>false</SDR10bit>\n\
        <HDRPlus>false</HDRPlus>\n\
        <ColourFormat>RGB</ColourFormat>\n\
    </colour>\n\
    <cursor>\n\
        <HardwareCursor>true</HardwareCursor>\n\
        <CursorMaxX>128</CursorMaxX>\n\
        <CursorMaxY>128</CursorMaxY>\n\
        <AlphaCursorSupport>true</AlphaCursorSupport>\n\
    </cursor>\n\
</vdd_settings>\n"
    )
}

/// 若 `C:\VirtualDisplayDriver\vdd_settings.xml` 尚未存在，写入默认单屏配置（不覆盖用户自定义配置）。
pub fn ensure_vdd_settings_xml_exists(target_w: u32, target_h: u32) -> Result<(), String> {
    let settings_path = Path::new(MTT_VDD_SETTINGS_FILE);
    if settings_path.exists() {
        return Ok(());
    }
    fs::create_dir_all(MTT_VDD_CONF_DIR).map_err(|e| format!("创建虚拟显示器配置目录失败：{e}"))?;
    let content = build_default_vdd_settings_xml(target_w, target_h);
    fs::write(settings_path, content).map_err(|e| format!("写入 vdd_settings.xml 失败：{e}"))?;
    Ok(())
}

/// 将控制指令编码为 UTF-16LE 字节流（对齐 MttVDD `Driver.cpp` 的 `ReadFile` 协议）。
pub fn encode_pipe_command_utf16le(cmd: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity((cmd.len() + 1) * 2);
    for unit in cmd.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// 向 `\\.\pipe\MTTVirtualDisplayPipe` 发送 UTF-16LE 指令。
pub fn send_vdd_pipe_command(
    command: &str,
    expect_reply: bool,
    wait_ms: u32,
) -> Result<Option<String>, String> {
    let pipe_w = to_wide(MTT_VDD_PIPE_NAME);
    unsafe {
        if WaitNamedPipeW(pipe_w.as_ptr(), wait_ms) == 0 {
            return Err("MttVDD 控制管道暂未就绪".to_string());
        }
        let handle = CreateFileW(
            pipe_w.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            null(),
            OPEN_EXISTING,
            0,
            null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err("无法连接 MttVDD 控制管道".to_string());
        }

        let payload = encode_pipe_command_utf16le(command);
        let mut written = 0u32;
        let write_ok = WriteFile(
            handle,
            payload.as_ptr().cast(),
            payload.len() as u32,
            &mut written,
            null_mut(),
        );
        if write_ok == 0 || written as usize != payload.len() {
            let _ = CloseHandle(handle);
            return Err(format!("向 MttVDD 发送指令 `{command}` 失败"));
        }

        let reply = if expect_reply {
            let mut buf = [0u8; 512];
            let mut read = 0u32;
            if ReadFile(
                handle,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut read,
                null_mut(),
            ) != 0
                && read > 0
            {
                Some(String::from_utf8_lossy(&buf[..read as usize]).to_string())
            } else {
                None
            }
        } else {
            None
        };

        let _ = CloseHandle(handle);
        Ok(reply)
    }
}

/// 确保 `MttVDD` 虚拟显示器在线并至少暴露 1 块虚拟屏。
pub fn ensure_vdd_online(target_w: u32, target_h: u32) -> Result<(), String> {
    let status = query_mtt_vdd_status();
    match status {
        VirtualDisplayDriverStatus::NotInstalled => {
            return Err(
                "尚未安装 MttVDD 虚拟显示器驱动，请先在「安全设置 → 虚拟屏扩展模式」完成驱动安装。"
                    .to_string(),
            );
        }
        VirtualDisplayDriverStatus::InstalledDisabled { .. } => {
            enable_mtt_vdd_device()?;
        }
        VirtualDisplayDriverStatus::InstalledReady { .. } => {}
    }

    ensure_vdd_settings_xml_exists(target_w, target_h)?;

    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        if let Ok(Some(reply)) = send_vdd_pipe_command("PING", true, 400)
            && reply.contains("PONG")
        {
            break;
        }
        if Instant::now() >= deadline {
            // 管道可能被禁用或未及时响应，交给后续 QDC_ALL_PATHS 检查是否已有可用路径
            break;
        }
        std::thread::sleep(Duration::from_millis(180));
    }

    Ok(())
}

/// 通知 MttVDD 确保至少有 1 块虚拟屏并重载适配器。
pub fn request_vdd_single_display() -> Result<(), String> {
    let _ = send_vdd_pipe_command("SETDISPLAYCOUNT 1", false, 1000)?;
    Ok(())
}

/// 后台一键下载并安装 `VirtualDrivers/Virtual-Display-Driver`（26.12.3，严格校验 SHA-256）。
pub fn install_mtt_vdd_driver() -> Result<(), String> {
    let temp_dir = std::env::temp_dir().join("VeilLock-VDD-Install");
    let _ = fs::remove_dir_all(&temp_dir);
    fs::create_dir_all(&temp_dir).map_err(|e| format!("创建驱动临时目录失败：{e}"))?;

    let vdd_zip = temp_dir.join("VirtualDisplayDriver-x64.Driver.Only.zip");
    let nefcon_zip = temp_dir.join("nefcon_v1.21.1.zip");
    let script_path = temp_dir.join("install_mttvdd.ps1");

    let run_res = (|| -> Result<(), String> {
        http_download_to_file(MTT_VDD_DRIVER_ZIP_URL, &vdd_zip, MAX_DRIVER_ZIP_BYTES)?;
        verify_sha256_strict(&vdd_zip, MTT_VDD_DRIVER_ZIP_SHA256, "MttVDD 驱动包")?;

        http_download_to_file(NEFCON_ZIP_URL, &nefcon_zip, MAX_DRIVER_ZIP_BYTES)?;
        verify_sha256_strict(&nefcon_zip, NEFCON_ZIP_SHA256, "NefCon 安装工具")?;

        ensure_vdd_settings_xml_exists(1920, 1080)?;

        let script = build_mtt_vdd_install_script();
        fs::write(&script_path, script).map_err(|e| format!("写入驱动安装脚本失败：{e}"))?;

        let mut cmd = Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &script_path.display().to_string(),
            "-TempDir",
            &temp_dir.display().to_string(),
            "-VddZip",
            &vdd_zip.display().to_string(),
            "-NefconZip",
            &nefcon_zip.display().to_string(),
        ]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let output = cmd
            .output()
            .map_err(|e| format!("启动驱动安装进程失败：{e}"))?;
        if !output.status.success() {
            let stderr = crate::win_util::decode_process_output(&output.stderr);
            let stdout = crate::win_util::decode_process_output(&output.stdout);
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            return Err(if detail.is_empty() {
                format!("安装 MttVDD 驱动失败（退出码 {:?}）", output.status.code())
            } else {
                format!("安装 MttVDD 驱动失败：{detail}")
            });
        }
        Ok(())
    })();

    let _ = fs::remove_dir_all(&temp_dir);
    run_res?;

    let status = query_mtt_vdd_status();
    if !status.is_installed() {
        return Err(
            "驱动安装命令已完成，但系统尚未枚举出 Root\\MttVDD 设备，请重启电脑或重试。"
                .to_string(),
        );
    }
    if matches!(status, VirtualDisplayDriverStatus::InstalledDisabled { .. }) {
        enable_mtt_vdd_device()?;
    }
    Ok(())
}

fn build_mtt_vdd_install_script() -> &'static str {
    r#"param(
    [Parameter(Mandatory=$true)][string]$TempDir,
    [Parameter(Mandatory=$true)][string]$VddZip,
    [Parameter(Mandatory=$true)][string]$NefconZip
)
$ErrorActionPreference = "Stop"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$OutputEncoding = [System.Text.Encoding]::UTF8

$vddOut = Join-Path $TempDir "vdd"
$nefOut = Join-Path $TempDir "nefcon"
Expand-Archive -LiteralPath $VddZip -DestinationPath $vddOut -Force
Expand-Archive -LiteralPath $NefconZip -DestinationPath $nefOut -Force

$infFile = Get-ChildItem -Path $vddOut -Recurse -Filter "MttVDD.inf" | Select-Object -First 1
if (-not $infFile) { throw "MttVDD.inf not found in driver archive" }
$catFile = Get-ChildItem -Path $vddOut -Recurse -Filter "mttvdd.cat" | Select-Object -First 1
if (-not $catFile) { throw "mttvdd.cat not found in driver archive" }

$nefconExe = Get-ChildItem -Path $nefOut -Recurse -Filter "nefconw.exe" |
    Where-Object { $_.FullName -match "\\x64\\" } | Select-Object -First 1
if (-not $nefconExe) {
    $nefconExe = Get-ChildItem -Path $nefOut -Recurse -Filter "nefconw.exe" | Select-Object -First 1
}
if (-not $nefconExe) { throw "nefconw.exe not found in NefCon archive" }

$catBytes = [System.IO.File]::ReadAllBytes($catFile.FullName)
$certs = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2Collection
$certs.Import($catBytes)
$certsDir = Join-Path $TempDir "certs"
New-Item -ItemType Directory -Path $certsDir -Force | Out-Null
foreach ($cert in $certs) {
    $cerPath = Join-Path $certsDir "$($cert.Thumbprint).cer"
    $exported = $cert.Export([System.Security.Cryptography.X509Certificates.X509ContentType]::Cert)
    [System.IO.File]::WriteAllBytes($cerPath, $exported)
    Import-Certificate -FilePath $cerPath -CertStoreLocation "Cert:\LocalMachine\TrustedPublisher" | Out-Null
}

$infArg = '"' + $infFile.FullName + '"'
$proc = Start-Process -FilePath $nefconExe.FullName -ArgumentList @("install", $infArg, '"Root\MttVDD"') -Wait -PassThru -WindowStyle Hidden
# 0 = ERROR_SUCCESS, 3010 = ERROR_SUCCESS_REBOOT_REQUIRED (driver installed successfully)
if ($proc.ExitCode -ne 0 -and $proc.ExitCode -ne 3010) {
    throw "nefconw.exe install Root\MttVDD failed with exit code $($proc.ExitCode)"
}
Start-Sleep -Seconds 3
"#
}

fn verify_sha256_strict(path: &Path, expected_hex: &str, label: &str) -> Result<(), String> {
    let actual = compute_file_sha256_hex(path)?;
    if !actual.eq_ignore_ascii_case(expected_hex) {
        return Err(format!(
            "{label} SHA-256 校验失败，已中止安装。\n预期：{expected_hex}\n实测：{actual}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_id_matcher_only_accepts_mtt_vdd() {
        assert!(hardware_ids_match_mtt_vdd(&["Root\\MttVDD".to_string()]));
        assert!(hardware_ids_match_mtt_vdd(&["root\\mttvdd".to_string()]));
        assert!(hardware_ids_match_mtt_vdd(&[
            "OTHER".to_string(),
            "MttVDD".to_string()
        ]));

        // 严禁误用第三方远程软件的私有虚拟显示驱动
        assert!(!hardware_ids_match_mtt_vdd(&[
            "Root\\OrayIddDriver".to_string()
        ]));
        assert!(!hardware_ids_match_mtt_vdd(&[
            "Root\\GameViewerVDD".to_string()
        ]));
        assert!(!hardware_ids_match_mtt_vdd(&[
            "PCI\\VEN_8086&DEV_4680".to_string()
        ]));
        assert!(!hardware_ids_match_mtt_vdd(&[]));
    }

    #[test]
    fn instance_id_matches_displayconfig_adapter_device_path() {
        assert!(instance_id_matches_adapter_path(
            "ROOT\\DISPLAY\\0002",
            r"\\?\ROOT#DISPLAY#0002#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
        ));
        assert!(!instance_id_matches_adapter_path(
            "ROOT\\DISPLAY\\0002",
            r"\\?\ROOT#DISPLAY#0000#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
        ));
        assert!(!instance_id_matches_adapter_path(
            "",
            r"\\?\ROOT#DISPLAY#0002#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
        ));
    }

    #[test]
    fn parse_multi_sz_splits_and_stops_at_double_null() {
        let mut raw = Vec::new();
        raw.extend("Root\\MttVDD".encode_utf16());
        raw.push(0);
        raw.extend("MttVDD".encode_utf16());
        raw.push(0);
        raw.push(0);
        raw.extend("TRAILING".encode_utf16());
        assert_eq!(
            parse_multi_sz_utf16(&raw),
            vec!["Root\\MttVDD".to_string(), "MttVDD".to_string()]
        );
    }

    #[test]
    fn pipe_command_uses_utf16le_without_nul_garbage() {
        let bytes = encode_pipe_command_utf16le("PING");
        assert_eq!(bytes, vec![b'P', 0, b'I', 0, b'N', 0, b'G', 0]);
    }

    #[test]
    fn default_vdd_settings_xml_includes_custom_resolution() {
        let xml = build_default_vdd_settings_xml(2560, 1600);
        assert!(xml.contains("<count>1</count>"));
        assert!(xml.contains("<width>2560</width>"));
        assert!(xml.contains("<height>1600</height>"));
        assert!(xml.contains("<width>1920</width>"));
    }

    #[test]
    fn pinned_sha256_constants_are_valid_hex() {
        for hex in [MTT_VDD_DRIVER_ZIP_SHA256, NEFCON_ZIP_SHA256] {
            assert_eq!(hex.len(), 64);
            assert!(hex.bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn install_script_is_ascii_starts_with_param_and_waits_for_nefcon() {
        let script = build_mtt_vdd_install_script();
        assert!(
            script.is_ascii(),
            "PowerShell 5.1 script should be pure ASCII"
        );
        assert!(script.starts_with("param("));
        assert!(script.contains("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8"));
        assert!(script.contains("Start-Process -FilePath $nefconExe.FullName"));
        assert!(script.contains("-Wait -PassThru"));
        assert!(script.contains("$proc.ExitCode -ne 0 -and $proc.ExitCode -ne 3010"));
        assert!(script.contains("Cert:\\LocalMachine\\TrustedPublisher"));
    }
}
