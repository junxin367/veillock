//! 应用内在线检查更新与一键下载升级模块（基于原生 WinHTTP 与 Windows CNG SHA-256，零额外第三方依赖）。
//! - 请求 GitHub Releases API (`releases/latest`) 对比当前版本；
//! - 校验下载地址必须来自可信 GitHub HTTPS 域名；
//! - 如 Release 附带 `SHA256SUMS.txt`，下载完成后自动计算安装包 SHA-256 并严格校验；
//! - 启动 NSIS 安装包并传入 `/UPGRADE`，实现关闭旧进程、保留密码配置、无缝覆盖升级并自动重启。

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_ALG_HANDLE, BCRYPT_HASH_HANDLE, BCRYPT_SHA256_ALGORITHM, BCryptCloseAlgorithmProvider,
    BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash, BCryptHashData,
    BCryptOpenAlgorithmProvider,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::crypto::bytes_to_hex;
use crate::win_util::to_wide;

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/junxin367/veillock/releases/latest";
pub const PROJECT_REPO_URL: &str = "https://github.com/junxin367/veillock";
pub const RELEASES_PAGE_URL: &str = "https://github.com/junxin367/veillock/releases";

const MAX_API_BODY_BYTES: usize = 512 * 1024;
const MAX_INSTALLER_BYTES: usize = 64 * 1024 * 1024;
const ALLOWED_HOSTS: [&str; 4] = [
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub prerelease: Option<String>,
}

impl SemVer {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let without_v = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        let without_build = without_v.split('+').next()?;
        let (core, prerelease) = match without_build.split_once('-') {
            Some((c, p)) if !p.is_empty() => (c, Some(p.to_string())),
            Some(_) => return None,
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next()?.parse::<u64>().ok()?;
        let patch = parts.next()?.parse::<u64>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
            prerelease,
        })
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.prerelease, &other.prerelease) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// 判断 `remote_tag` 是否严格高于 `current_version`。
pub fn is_newer_version(current_version: &str, remote_tag: &str) -> bool {
    match (SemVer::parse(current_version), SemVer::parse(remote_tag)) {
        (Some(cur), Some(rem)) => rem > cur,
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub html_url: String,
    pub body: String,
    pub installer_name: Option<String>,
    pub installer_url: Option<String>,
    pub checksums_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    /// 仓库尚无正式 Release。
    NoReleaseYet { current_version: String },
    /// 当前已是最新版本。
    UpToDate {
        current_version: String,
        latest_tag: String,
    },
    /// 发现更新版本。
    UpdateAvailable {
        current_version: String,
        release: ReleaseInfo,
    },
}

#[derive(Clone, Debug)]
pub struct DownloadedInstaller {
    pub tag_name: String,
    pub file_path: PathBuf,
    pub sha256_verified: bool,
}

/// 校验并拆解 HTTPS URL，强制仅允许可信 GitHub 域名。
pub fn parse_trusted_https_url(url: &str) -> Result<(String, u16, String), String> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .ok_or_else(|| "仅允许使用 HTTPS 协议访问更新服务".to_string())?;
    if rest.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("更新链接包含非法空白或控制字符".to_string());
    }
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err("更新链接主机格式无效".to_string());
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            let port_num = p
                .parse::<u16>()
                .map_err(|_| "更新链接端口无效".to_string())?;
            (h, port_num)
        }
        None => (authority, 443),
    };
    let host_lower = host.to_ascii_lowercase();
    if !ALLOWED_HOSTS.contains(&host_lower.as_str()) {
        return Err(format!("拒绝访问非官方更新域名：{host}"));
    }
    Ok((host_lower, port, path.to_string()))
}

struct WinHttpHandle(*mut core::ffi::c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
            self.0 = null_mut();
        }
    }
}

fn open_winhttp_session() -> Result<WinHttpHandle, String> {
    let ua = to_wide(&format!("VeilLock/{APP_VERSION}"));
    let mut handle = unsafe {
        WinHttpOpen(
            ua.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        )
    };
    if handle.is_null() {
        handle = unsafe {
            WinHttpOpen(
                ua.as_ptr(),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                null(),
                null(),
                0,
            )
        };
    }
    if handle.is_null() {
        return Err("初始化 Windows 网络会话失败".to_string());
    }
    unsafe {
        let _ = WinHttpSetTimeouts(handle, 8_000, 10_000, 15_000, 30_000);
    }
    Ok(WinHttpHandle(handle))
}

fn http_get_bytes(
    url: &str,
    extra_headers: &str,
    max_bytes: usize,
) -> Result<(u32, Vec<u8>), String> {
    let (host, port, path) = parse_trusted_https_url(url)?;
    let session = open_winhttp_session()?;
    let host_w = to_wide(&host);
    let connect = unsafe { WinHttpConnect(session.0, host_w.as_ptr(), port, 0) };
    if connect.is_null() {
        return Err(format!("无法连接到更新服务器 {host}"));
    }
    let connect = WinHttpHandle(connect);

    let verb_w = to_wide("GET");
    let path_w = to_wide(&path);
    let request = unsafe {
        WinHttpOpenRequest(
            connect.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        )
    };
    if request.is_null() {
        return Err("创建 HTTPS 更新请求失败".to_string());
    }
    let request = WinHttpHandle(request);

    let headers_w = if extra_headers.is_empty() {
        None
    } else {
        Some(to_wide(extra_headers))
    };
    let send_ok = unsafe {
        match headers_w.as_ref() {
            Some(h) => WinHttpSendRequest(request.0, h.as_ptr(), u32::MAX, null(), 0, 0, 0),
            None => WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0),
        }
    };
    if send_ok == 0 {
        return Err("连接 GitHub 失败，请检查网络或代理设置".to_string());
    }
    if unsafe { WinHttpReceiveResponse(request.0, null_mut()) } == 0 {
        return Err("接收 GitHub 响应超时或失败".to_string());
    }

    let mut status_code: u32 = 0;
    let mut status_len: u32 = size_of::<u32>() as u32;
    let q_ok = unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&mut status_code as *mut u32).cast(),
            &mut status_len,
            null_mut(),
        )
    };
    if q_ok == 0 {
        return Err("读取 HTTP 状态码失败".to_string());
    }

    let mut body = Vec::new();
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let mut avail: u32 = 0;
        if unsafe { WinHttpQueryDataAvailable(request.0, &mut avail) } == 0 {
            return Err("读取更新响应数据失败".to_string());
        }
        if avail == 0 {
            break;
        }
        let to_read = (avail as usize).min(buf.len());
        let mut read_now: u32 = 0;
        if unsafe {
            WinHttpReadData(
                request.0,
                buf.as_mut_ptr().cast(),
                to_read as u32,
                &mut read_now,
            )
        } == 0
        {
            return Err("下载更新数据中断".to_string());
        }
        if read_now == 0 {
            break;
        }
        if body.len().saturating_add(read_now as usize) > max_bytes {
            return Err("更新响应体积超出安全上限".to_string());
        }
        body.extend_from_slice(&buf[..read_now as usize]);
    }

    Ok((status_code, body))
}

pub(crate) fn http_download_to_file(
    url: &str,
    dest_path: &Path,
    max_bytes: usize,
) -> Result<(), String> {
    let (host, port, path) = parse_trusted_https_url(url)?;
    let session = open_winhttp_session()?;
    let host_w = to_wide(&host);
    let connect = unsafe { WinHttpConnect(session.0, host_w.as_ptr(), port, 0) };
    if connect.is_null() {
        return Err(format!("无法连接到下载服务器 {host}"));
    }
    let connect = WinHttpHandle(connect);

    let verb_w = to_wide("GET");
    let path_w = to_wide(&path);
    let request = unsafe {
        WinHttpOpenRequest(
            connect.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        )
    };
    if request.is_null() {
        return Err("创建下载请求失败".to_string());
    }
    let request = WinHttpHandle(request);

    if unsafe { WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0) } == 0 {
        return Err("发送安装包下载请求失败".to_string());
    }
    if unsafe { WinHttpReceiveResponse(request.0, null_mut()) } == 0 {
        return Err("等待安装包下载响应失败".to_string());
    }

    let mut status_code: u32 = 0;
    let mut status_len: u32 = size_of::<u32>() as u32;
    let q_ok = unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&mut status_code as *mut u32).cast(),
            &mut status_len,
            null_mut(),
        )
    };
    if q_ok == 0 || status_code != 200 {
        return Err(format!("安装包下载失败（HTTP {status_code}）"));
    }

    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建临时更新目录失败：{e}"))?;
    }
    let part_path = dest_path.with_extension("exe.part");
    let mut file = File::create(&part_path).map_err(|e| format!("创建下载临时文件失败：{e}"))?;
    let mut total: usize = 0;
    let mut buf = vec![0u8; 32 * 1024];
    let write_res: Result<(), String> = (|| {
        loop {
            let mut avail: u32 = 0;
            if unsafe { WinHttpQueryDataAvailable(request.0, &mut avail) } == 0 {
                return Err("下载安装包时连接中断".to_string());
            }
            if avail == 0 {
                break;
            }
            let to_read = (avail as usize).min(buf.len());
            let mut read_now: u32 = 0;
            if unsafe {
                WinHttpReadData(
                    request.0,
                    buf.as_mut_ptr().cast(),
                    to_read as u32,
                    &mut read_now,
                )
            } == 0
            {
                return Err("读取安装包数据流失败".to_string());
            }
            if read_now == 0 {
                break;
            }
            total = total.saturating_add(read_now as usize);
            if total > max_bytes {
                return Err("下载的安装包体积超出安全上限".to_string());
            }
            file.write_all(&buf[..read_now as usize])
                .map_err(|e| format!("写入安装包临时文件失败：{e}"))?;
        }
        file.flush()
            .map_err(|e| format!("刷新安装包临时文件失败：{e}"))?;
        if total == 0 {
            return Err("下载的安装包为空文件".to_string());
        }
        Ok(())
    })();

    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&part_path);
        return Err(err);
    }

    if dest_path.exists() {
        let _ = fs::remove_file(dest_path);
    }
    fs::rename(&part_path, dest_path).map_err(|e| {
        let _ = fs::remove_file(&part_path);
        format!("保存安装包文件失败：{e}")
    })?;
    Ok(())
}

/// 检查 GitHub Releases 最新版本。
pub fn check_latest_release() -> Result<UpdateCheckOutcome, String> {
    let headers = "Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28\r\n";
    let (status, body) = http_get_bytes(LATEST_RELEASE_API_URL, headers, MAX_API_BODY_BYTES)?;
    if status == 404 {
        return Ok(UpdateCheckOutcome::NoReleaseYet {
            current_version: APP_VERSION.to_string(),
        });
    }
    if status != 200 {
        return Err(format!(
            "GitHub API 返回异常状态码（HTTP {status}），请稍后重试"
        ));
    }
    let text =
        String::from_utf8(body).map_err(|_| "GitHub 响应不是有效的 UTF-8 文本".to_string())?;
    let release = parse_latest_release_json(&text)?;
    if is_newer_version(APP_VERSION, &release.tag_name) {
        Ok(UpdateCheckOutcome::UpdateAvailable {
            current_version: APP_VERSION.to_string(),
            release,
        })
    } else {
        Ok(UpdateCheckOutcome::UpToDate {
            current_version: APP_VERSION.to_string(),
            latest_tag: release.tag_name,
        })
    }
}

/// 下载最新安装包并在存在 `SHA256SUMS.txt` 时执行严格哈希校验。
pub fn download_release_installer(release: &ReleaseInfo) -> Result<DownloadedInstaller, String> {
    let installer_url = release.installer_url.as_deref().ok_or_else(|| {
        "该版本未附带 Windows 安装包，请前往 GitHub Release 页面手动下载".to_string()
    })?;
    let file_name = sanitize_file_name(
        release
            .installer_name
            .as_deref()
            .unwrap_or("VeilLock-Setup.exe"),
    );
    let dest_dir = std::env::temp_dir().join("VeilLock-Update");
    let dest_path = dest_dir.join(&file_name);

    http_download_to_file(installer_url, &dest_path, MAX_INSTALLER_BYTES)?;

    let mut sha256_verified = false;
    if let Some(checksums_url) = release.checksums_url.as_deref() {
        let (status, sum_bytes) = http_get_bytes(checksums_url, "", 64 * 1024)?;
        if status == 200
            && let Ok(sum_text) = String::from_utf8(sum_bytes)
            && let Some(expected_hex) = find_expected_sha256(&sum_text, &file_name)
        {
            let actual_hex = compute_file_sha256_hex(&dest_path)?;
            if !actual_hex.eq_ignore_ascii_case(&expected_hex) {
                let _ = fs::remove_file(&dest_path);
                return Err(format!(
                    "安装包 SHA-256 完整性校验失败，已自动删除损坏文件。\n预期：{expected_hex}\n实测：{actual_hex}"
                ));
            }
            sha256_verified = true;
        }
    }

    Ok(DownloadedInstaller {
        tag_name: release.tag_name.clone(),
        file_path: dest_path,
        sha256_verified,
    })
}

/// 启动下载好的 NSIS 安装包并传入 `/UPGRADE` 参数触发覆盖升级。
pub fn launch_installer_for_upgrade(installer_path: &Path) -> Result<(), String> {
    if !installer_path.is_file() {
        return Err("安装包文件不存在或已被移除".to_string());
    }
    let verb_w = to_wide("runas");
    let path_w = to_wide(&installer_path.display().to_string());
    let params_w = to_wide("/UPGRADE");
    let ret = unsafe {
        ShellExecuteW(
            null_mut(),
            verb_w.as_ptr(),
            path_w.as_ptr(),
            params_w.as_ptr(),
            null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if ret <= 32 {
        return Err(format!("启动升级安装包失败（错误码 {ret}）"));
    }
    Ok(())
}

/// 使用系统默认浏览器打开 GitHub Release 页面。
pub fn open_release_page(url: &str) -> Result<(), String> {
    parse_trusted_https_url(url)?;
    let verb_w = to_wide("open");
    let url_w = to_wide(url);
    let ret = unsafe {
        ShellExecuteW(
            null_mut(),
            verb_w.as_ptr(),
            url_w.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if ret <= 32 {
        return Err(format!("无法打开浏览器页面（错误码 {ret}）"));
    }
    Ok(())
}

/// 格式化用于确认弹窗展示的简明更新说明摘要（最多取前 6 行非空内容）。
pub fn summarize_release_notes(body: &str) -> String {
    let mut lines = Vec::new();
    for raw in body.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        lines.push(trimmed);
        if lines.len() >= 6 {
            break;
        }
    }
    if lines.is_empty() {
        "查看 GitHub Release 页面了解详细变更内容。".to_string()
    } else {
        lines.join("\n")
    }
}

fn sanitize_file_name(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("VeilLock-Setup.exe");
    let cleaned: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    if cleaned.ends_with(".exe") && cleaned.len() > 4 {
        cleaned
    } else {
        "VeilLock-Setup.exe".to_string()
    }
}

/// 从 `SHA256SUMS.txt` 内容中查找指定文件名的 64 位十六进制 SHA-256。
pub fn find_expected_sha256(content: &str, file_name: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?;
        let target = parts.next()?.trim_start_matches('*');
        let target_base = Path::new(target)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(target);
        if hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && target_base.eq_ignore_ascii_case(file_name)
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// 使用 Windows CNG SHA-256 计算本地文件的十六进制摘要。
pub fn compute_file_sha256_hex(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("打开待校验文件失败：{e}"))?;
    let mut alg: BCRYPT_ALG_HANDLE = null_mut();
    let st = unsafe { BCryptOpenAlgorithmProvider(&mut alg, BCRYPT_SHA256_ALGORITHM, null(), 0) };
    if st < 0 {
        return Err(format!(
            "初始化 SHA-256 算法失败：NTSTATUS 0x{:08X}",
            st as u32
        ));
    }

    let mut hash_handle: BCRYPT_HASH_HANDLE = null_mut();
    let create_st = unsafe { BCryptCreateHash(alg, &mut hash_handle, null_mut(), 0, null(), 0, 0) };
    if create_st < 0 {
        unsafe {
            let _ = BCryptCloseAlgorithmProvider(alg, 0);
        }
        return Err(format!(
            "创建 SHA-256 哈希句柄失败：NTSTATUS 0x{:08X}",
            create_st as u32
        ));
    }

    let mut digest = [0u8; 32];
    let res: Result<(), String> = (|| {
        let mut buf = [0u8; 32 * 1024];
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| format!("读取待校验文件失败：{e}"))?;
            if n == 0 {
                break;
            }
            let h_st = unsafe { BCryptHashData(hash_handle, buf.as_ptr(), n as u32, 0) };
            if h_st < 0 {
                return Err(format!("计算 SHA-256 失败：NTSTATUS 0x{:08X}", h_st as u32));
            }
        }
        let fin_st =
            unsafe { BCryptFinishHash(hash_handle, digest.as_mut_ptr(), digest.len() as u32, 0) };
        if fin_st < 0 {
            return Err(format!(
                "完成 SHA-256 摘要计算失败：NTSTATUS 0x{:08X}",
                fin_st as u32
            ));
        }
        Ok(())
    })();

    unsafe {
        let _ = BCryptDestroyHash(hash_handle);
        let _ = BCryptCloseAlgorithmProvider(alg, 0);
    }
    res?;
    Ok(bytes_to_hex(&digest))
}

/// 解析 GitHub `/releases/latest` JSON，提取版本号、页面链接、更新说明及安装包/校验文件资产。
pub fn parse_latest_release_json(json: &str) -> Result<ReleaseInfo, String> {
    let tag_name = extract_top_level_json_string(json, "tag_name")
        .ok_or_else(|| "GitHub Release 响应缺少 tag_name 字段".to_string())?;
    let html_url = extract_top_level_json_string(json, "html_url")
        .unwrap_or_else(|| RELEASES_PAGE_URL.to_string());
    let body = extract_top_level_json_string(json, "body").unwrap_or_default();

    let assets = extract_release_assets(json);
    let mut installer_name = None;
    let mut installer_url = None;
    let mut checksums_url = None;

    for (name, url) in &assets {
        let lower = name.to_ascii_lowercase();
        if lower == "sha256sums.txt" {
            checksums_url = Some(url.clone());
        } else if lower.ends_with(".exe") && lower.contains("setup") && installer_url.is_none() {
            installer_name = Some(name.clone());
            installer_url = Some(url.clone());
        }
    }
    // 兜底：若没有带 Setup 的 exe，则取第一个 .exe 资产
    if installer_url.is_none() {
        for (name, url) in &assets {
            if name.to_ascii_lowercase().ends_with(".exe") {
                installer_name = Some(name.clone());
                installer_url = Some(url.clone());
                break;
            }
        }
    }

    Ok(ReleaseInfo {
        tag_name,
        html_url,
        body,
        installer_name,
        installer_url,
        checksums_url,
    })
}

fn extract_top_level_json_string(json: &str, target_key: &str) -> Option<String> {
    let bytes = json.as_bytes();
    let mut i = 0usize;
    let mut depth = 0i32;

    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                i += 1;
            }
            b'"' => {
                let (s, next_i) = parse_json_string(json, i)?;
                i = next_i;
                if depth == 1 {
                    let after_ws = skip_ws(bytes, i);
                    if after_ws < bytes.len() && bytes[after_ws] == b':' {
                        let val_start = skip_ws(bytes, after_ws + 1);
                        if s == target_key {
                            if val_start < bytes.len() && bytes[val_start] == b'"' {
                                let (val, _) = parse_json_string(json, val_start)?;
                                return Some(val);
                            }
                            return None;
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn extract_release_assets(json: &str) -> Vec<(String, String)> {
    let bytes = json.as_bytes();
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut assets_array_start = None;

    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                i += 1;
            }
            b'"' => {
                let Some((s, next_i)) = parse_json_string(json, i) else {
                    break;
                };
                i = next_i;
                if depth == 1 && s == "assets" {
                    let after_ws = skip_ws(bytes, i);
                    if after_ws < bytes.len() && bytes[after_ws] == b':' {
                        let val_start = skip_ws(bytes, after_ws + 1);
                        if val_start < bytes.len() && bytes[val_start] == b'[' {
                            assets_array_start = Some(val_start);
                            break;
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }

    let Some(start) = assets_array_start else {
        return Vec::new();
    };

    let mut results = Vec::new();
    let mut idx = start + 1;
    let mut arr_depth = 1i32;
    let mut cur_name: Option<String> = None;
    let mut cur_url: Option<String> = None;

    while idx < bytes.len() && arr_depth > 0 {
        match bytes[idx] {
            b'[' => {
                arr_depth += 1;
                idx += 1;
            }
            b']' => {
                arr_depth -= 1;
                idx += 1;
            }
            b'{' => {
                arr_depth += 1;
                if arr_depth == 2 {
                    cur_name = None;
                    cur_url = None;
                }
                idx += 1;
            }
            b'}' => {
                if arr_depth == 2
                    && let (Some(n), Some(u)) = (cur_name.take(), cur_url.take())
                {
                    results.push((n, u));
                }
                arr_depth -= 1;
                idx += 1;
            }
            b'"' => {
                let Some((s, next_i)) = parse_json_string(json, idx) else {
                    break;
                };
                idx = next_i;
                if arr_depth == 2 {
                    let after_ws = skip_ws(bytes, idx);
                    if after_ws < bytes.len() && bytes[after_ws] == b':' {
                        let val_start = skip_ws(bytes, after_ws + 1);
                        if val_start < bytes.len()
                            && bytes[val_start] == b'"'
                            && let Some((val, after_val)) = parse_json_string(json, val_start)
                        {
                            if s == "name" {
                                cur_name = Some(val);
                            } else if s == "browser_download_url" {
                                cur_url = Some(val);
                            }
                            idx = after_val;
                        }
                    }
                }
            }
            _ => idx += 1,
        }
    }

    results
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn parse_json_string(src: &str, quote_pos: usize) -> Option<(String, usize)> {
    let bytes = src.as_bytes();
    if bytes.get(quote_pos) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = quote_pos + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Some((out, i + 1));
        }
        if b == b'\\' {
            i += 1;
            if i >= bytes.len() {
                return None;
            }
            match bytes[i] {
                b'"' => {
                    out.push('"');
                    i += 1;
                }
                b'\\' => {
                    out.push('\\');
                    i += 1;
                }
                b'/' => {
                    out.push('/');
                    i += 1;
                }
                b'b' => {
                    out.push('\u{0008}');
                    i += 1;
                }
                b'f' => {
                    out.push('\u{000C}');
                    i += 1;
                }
                b'n' => {
                    out.push('\n');
                    i += 1;
                }
                b'r' => {
                    out.push('\r');
                    i += 1;
                }
                b't' => {
                    out.push('\t');
                    i += 1;
                }
                b'u' => {
                    let hex = src.get(i + 1..i + 5)?;
                    let code = u16::from_str_radix(hex, 16).ok()?;
                    i += 5;
                    if (0xD800..=0xDBFF).contains(&code)
                        && bytes.get(i) == Some(&b'\\')
                        && bytes.get(i + 1) == Some(&b'u')
                    {
                        let low_hex = src.get(i + 2..i + 6)?;
                        let low = u16::from_str_radix(low_hex, 16).ok()?;
                        if (0xDC00..=0xDFFF).contains(&low) {
                            let combined =
                                0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            if let Some(ch) = char::from_u32(combined) {
                                out.push(ch);
                            }
                            i += 6;
                            continue;
                        }
                    }
                    if let Some(ch) = char::from_u32(code as u32) {
                        out.push(ch);
                    }
                }
                other => {
                    out.push(other as char);
                    i += 1;
                }
            }
        } else {
            let ch = src[i..].chars().next()?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_v_prefix_and_prerelease() {
        assert!(is_newer_version("0.2.0", "v0.2.1"));
        assert!(is_newer_version("0.2.0", "v0.3.0"));
        assert!(is_newer_version("0.2.0", "1.0.0"));
        assert!(is_newer_version("0.2.0-beta.1", "v0.2.0"));
        assert!(!is_newer_version("0.2.0", "v0.2.0"));
        assert!(!is_newer_version("0.2.0", "v0.1.9"));
        assert!(!is_newer_version("0.2.0", "v0.2.0-rc.1"));
        assert!(!is_newer_version("0.2.0", "invalid"));
    }

    #[test]
    fn parses_github_release_json_and_picks_setup_installer_and_checksums() {
        let sample = r###"{
            "tag_name": "v0.3.0",
            "html_url": "https://github.com/junxin367/veillock/releases/tag/v0.3.0",
            "body": "## 更新内容\r\n- 新增安装包与一键升级\r\n- 优化托盘菜单",
            "assets": [
                {
                    "name": "VeilLock-0.3.0-windows-x64-portable.zip",
                    "uploader": { "name": "github-actions" },
                    "browser_download_url": "https://github.com/junxin367/veillock/releases/download/v0.3.0/VeilLock-0.3.0-windows-x64-portable.zip"
                },
                {
                    "name": "VeilLock-Setup-0.3.0-x64.exe",
                    "browser_download_url": "https://github.com/junxin367/veillock/releases/download/v0.3.0/VeilLock-Setup-0.3.0-x64.exe"
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://github.com/junxin367/veillock/releases/download/v0.3.0/SHA256SUMS.txt"
                }
            ]
        }"###;

        let parsed = parse_latest_release_json(sample).unwrap();
        assert_eq!(parsed.tag_name, "v0.3.0");
        assert_eq!(
            parsed.html_url,
            "https://github.com/junxin367/veillock/releases/tag/v0.3.0"
        );
        assert!(parsed.body.contains("新增安装包与一键升级"));
        assert_eq!(
            parsed.installer_name.as_deref(),
            Some("VeilLock-Setup-0.3.0-x64.exe")
        );
        assert_eq!(
            parsed.installer_url.as_deref(),
            Some(
                "https://github.com/junxin367/veillock/releases/download/v0.3.0/VeilLock-Setup-0.3.0-x64.exe"
            )
        );
        assert_eq!(
            parsed.checksums_url.as_deref(),
            Some("https://github.com/junxin367/veillock/releases/download/v0.3.0/SHA256SUMS.txt")
        );
    }

    #[test]
    fn trusted_url_parser_allows_github_and_rejects_untrusted_or_http() {
        let (host, port, path) = parse_trusted_https_url(
            "https://api.github.com/repos/junxin367/veillock/releases/latest",
        )
        .unwrap();
        assert_eq!(host, "api.github.com");
        assert_eq!(port, 443);
        assert_eq!(path, "/repos/junxin367/veillock/releases/latest");

        assert!(parse_trusted_https_url("http://github.com/junxin367/veillock").is_err());
        assert!(parse_trusted_https_url("https://evil.example.com/setup.exe").is_err());
        assert!(parse_trusted_https_url("https://github.com@evil.com/setup.exe").is_err());
    }

    #[test]
    fn sha256_file_hash_and_checksums_lookup_match_known_vector() {
        let tmp =
            std::env::temp_dir().join(format!("veillock_sha_test_{}.bin", std::process::id()));
        fs::write(&tmp, b"abc").unwrap();
        let digest = compute_file_sha256_hex(&tmp).unwrap();
        let _ = fs::remove_file(&tmp);
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let sums = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  VeilLock-Setup-0.3.0-x64.exe\n";
        assert_eq!(
            find_expected_sha256(sums, "VeilLock-Setup-0.3.0-x64.exe").as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(find_expected_sha256(sums, "other.exe"), None);
    }
}
