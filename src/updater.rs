use crate::diag;
use std::ffi::{c_void, OsStr};
use std::fs::{self, File};
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use windows::core::PCWSTR;
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WinHttpSetTimeouts, INTERNET_DEFAULT_HTTPS_PORT,
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP,
    WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const MSIX_STORE_BUILD: bool = cfg!(feature = "msix-store");
pub const RELEASES_PAGE_URL: &str = "https://github.com/Warabimochiy/ReplayRS/releases";
const API_LATEST_URL: &str = "https://api.github.com/repos/Warabimochiy/ReplayRS/releases/latest";

#[derive(Debug, Clone)]
pub struct ReleaseAsset {
    pub name: String,
    pub download_url: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub version: String,
    pub html_url: String,
    pub notes_preview: String,
    pub installer_asset: Option<ReleaseAsset>,
    pub portable_asset: Option<ReleaseAsset>,
    pub sha256sums_url: Option<String>,
    pub is_newer: bool,
}

#[derive(Debug, Clone)]
pub enum UpdateCheckOutcome {
    UpToDate(ReleaseInfo),
    UpdateAvailable(ReleaseInfo),
    Failed(String),
}

#[derive(Debug, Clone)]
pub enum UpdateDownloadEvent {
    Progress { downloaded: u64, total: u64 },
    Verifying,
    Launched { is_portable: bool },
    Failed(String),
}

pub fn parse_semver(s: &str) -> Option<(u32, u32, u32)> {
    let trimmed = s.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next().unwrap_or("0").parse().ok()?;
    let patch: u32 = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

pub fn is_newer_version(latest: &str, current: &str) -> bool {
    match (parse_semver(latest), parse_semver(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

pub fn current_arch_label() -> &'static str {
    if cfg!(target_arch = "x86") {
        "x86 (32-bit)"
    } else if cfg!(target_arch = "aarch64") {
        "ARM64"
    } else {
        "x64 (64-bit)"
    }
}

/// Validates that an untrusted release asset name is a plain single-segment filename
/// with no path traversal, drive prefix, slashes, or control characters.
pub fn is_safe_asset_filename(name: &str) -> bool {
    if name.is_empty() || name.len() > 128 {
        return false;
    }
    if name == "." || name == ".." || name.contains("..") {
        return false;
    }
    if name.chars().any(|c| {
        c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
    }) {
        return false;
    }
    Path::new(name).file_name() == Some(OsStr::new(name))
}

pub fn open_url_in_browser(url: &str) {
    if !url.starts_with("https://") {
        return;
    }
    let verb = to_wide("open");
    let target = to_wide(url);
    unsafe {
        let _ = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

pub fn check_latest_release() -> UpdateCheckOutcome {
    if MSIX_STORE_BUILD {
        return UpdateCheckOutcome::Failed("Updates are managed by Microsoft Store".into());
    }
    match winhttp_get_bytes(API_LATEST_URL, 2 * 1024 * 1024) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            match parse_github_release_json(&text, CURRENT_VERSION) {
                Some(info) => {
                    diag::log_info(
                        "updater",
                        &format!(
                            "Checked GitHub latest release: current=v{} latest={} newer={}",
                            CURRENT_VERSION, info.tag_name, info.is_newer
                        ),
                    );
                    if info.is_newer {
                        UpdateCheckOutcome::UpdateAvailable(info)
                    } else {
                        UpdateCheckOutcome::UpToDate(info)
                    }
                }
                None => UpdateCheckOutcome::Failed("Invalid release response from GitHub".into()),
            }
        }
        Err(e) => {
            diag::log_warn("updater", &format!("Update check failed: {}", e));
            UpdateCheckOutcome::Failed(e)
        }
    }
}

pub fn download_and_launch_update<F>(info: &ReleaseInfo, is_portable: bool, mut on_event: F)
where
    F: FnMut(UpdateDownloadEvent),
{
    if MSIX_STORE_BUILD {
        on_event(UpdateDownloadEvent::Failed(
            "Updates are managed by Microsoft Store".into(),
        ));
        return;
    }
    let asset = if is_portable {
        info.portable_asset
            .as_ref()
            .or(info.installer_asset.as_ref())
    } else {
        info.installer_asset
            .as_ref()
            .or(info.portable_asset.as_ref())
    };

    let Some(asset) = asset else {
        on_event(UpdateDownloadEvent::Failed(
            "No downloadable asset found in release".into(),
        ));
        return;
    };

    if !is_safe_asset_filename(&asset.name) {
        on_event(UpdateDownloadEvent::Failed(
            "Rejected unsafe asset filename".into(),
        ));
        return;
    }
    if !asset.download_url.starts_with("https://") {
        on_event(UpdateDownloadEvent::Failed(
            "Insecure download URL rejected".into(),
        ));
        return;
    }

    let safe_ver: String = info
        .version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-' || *c == '_')
        .collect();
    let dir = std::env::temp_dir().join(format!("ReplayRS-Update-{}", safe_ver));
    if let Err(e) = fs::create_dir_all(&dir) {
        on_event(UpdateDownloadEvent::Failed(format!(
            "Failed to create temp folder: {}",
            e
        )));
        return;
    }
    let dst_path = dir.join(&asset.name);

    // Stream SHA-256 while downloading (zero extra RAM / disk read)
    let actual_hex = match winhttp_download_to_file_with_sha256(
        &asset.download_url,
        &dst_path,
        asset.size,
        |dl, tot| {
            on_event(UpdateDownloadEvent::Progress {
                downloaded: dl,
                total: tot,
            });
        },
    ) {
        Ok(h) => h,
        Err(e) => {
            let _ = fs::remove_file(&dst_path);
            on_event(UpdateDownloadEvent::Failed(e));
            return;
        }
    };

    // Fail-closed SHA-256 verification whenever SHA256SUMS.txt is published with the release
    if let Some(ref sums_url) = info.sha256sums_url {
        on_event(UpdateDownloadEvent::Verifying);
        let sums_bytes = match winhttp_get_bytes(sums_url, 256 * 1024) {
            Ok(b) => b,
            Err(e) => {
                let _ = fs::remove_file(&dst_path);
                diag::log_error(
                    "updater",
                    &format!("Failed to download SHA256SUMS.txt ({}); aborting update", e),
                );
                on_event(UpdateDownloadEvent::Failed(format!(
                    "SHA-256 checksum download failed: {}",
                    e
                )));
                return;
            }
        };
        let sums_text = String::from_utf8_lossy(&sums_bytes);
        let Some(expected_hex) = parse_sha256sums(&sums_text, &asset.name) else {
            let _ = fs::remove_file(&dst_path);
            diag::log_error(
                "updater",
                &format!("SHA256SUMS.txt missing entry for {}; aborting update", asset.name),
            );
            on_event(UpdateDownloadEvent::Failed(
                "SHA-256 entry missing in SHA256SUMS.txt; downloaded file deleted.".into(),
            ));
            return;
        };
        if !actual_hex.eq_ignore_ascii_case(&expected_hex) {
            let _ = fs::remove_file(&dst_path);
            diag::log_error(
                "updater",
                &format!(
                    "SHA-256 mismatch for {}: expected={} actual={}",
                    asset.name, expected_hex, actual_hex
                ),
            );
            on_event(UpdateDownloadEvent::Failed(
                "SHA-256 verification failed! Downloaded file deleted.".into(),
            ));
            return;
        }
        diag::log_info(
            "updater",
            &format!("SHA-256 verified OK for {}", asset.name),
        );
    }

    let launch_as_installer = !is_portable && asset.name.to_ascii_lowercase().ends_with(".exe");
    if launch_as_installer {
        let verb = to_wide("open");
        let file = to_wide(&dst_path.to_string_lossy());
        let dir_w = to_wide(&dir.to_string_lossy());
        unsafe {
            let h = ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(file.as_ptr()),
                PCWSTR::null(),
                PCWSTR(dir_w.as_ptr()),
                SW_SHOWNORMAL,
            );
            if (h.0 as isize) <= 32 {
                on_event(UpdateDownloadEvent::Failed(
                    "Failed to launch installer executable".into(),
                ));
                return;
            }
        }
        on_event(UpdateDownloadEvent::Launched { is_portable: false });
    } else {
        // Portable ZIP: use raw_arg so Rust does not escape quotes for explorer.exe /select
        let raw = format!("/select,\"{}\"", dst_path.to_string_lossy());
        let _ = std::process::Command::new("explorer.exe").raw_arg(raw).spawn();
        on_event(UpdateDownloadEvent::Launched { is_portable: true });
    }
}

// =========================================================================
// Native WinHTTP HTTPS Client (zero external crate dependencies)
// =========================================================================

struct WinHttpGuard(*mut c_void);

impl Drop for WinHttpGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// Structurally enforces child-first drop order: `request` -> `connect` -> `session`.
struct HttpsRequest {
    request: WinHttpGuard,
    _connect: WinHttpGuard,
    _session: WinHttpGuard,
    content_len: u64,
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn parse_https_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| "Only https:// URLs are supported".to_string())?;
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if host_port.is_empty() {
        return Err("Empty URL host".into());
    }
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>()
                .map_err(|_| "Invalid URL port".to_string())?,
        ),
        None => (host_port.to_string(), INTERNET_DEFAULT_HTTPS_PORT),
    };
    Ok((host, port, path.to_string()))
}

unsafe fn open_https_request(url: &str) -> Result<HttpsRequest, String> {
    let (host, port, path) = parse_https_url(url)?;
    let ua = to_wide(&format!("ReplayRS/{}", CURRENT_VERSION));

    let mut session = WinHttpOpen(
        PCWSTR(ua.as_ptr()),
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
        PCWSTR::null(),
        PCWSTR::null(),
        0,
    );
    if session.is_null() {
        session = WinHttpOpen(
            PCWSTR(ua.as_ptr()),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
    }
    if session.is_null() {
        return Err("WinHttpOpen failed".into());
    }
    let session_guard = WinHttpGuard(session);
    let _ = WinHttpSetTimeouts(session, 10_000, 10_000, 15_000, 30_000);

    let host_w = to_wide(&host);
    let connect = WinHttpConnect(session, PCWSTR(host_w.as_ptr()), port, 0);
    if connect.is_null() {
        return Err(format!("WinHttpConnect failed for {}", host));
    }
    let connect_guard = WinHttpGuard(connect);

    let verb_w = to_wide("GET");
    let path_w = to_wide(&path);
    let request = WinHttpOpenRequest(
        connect,
        PCWSTR(verb_w.as_ptr()),
        PCWSTR(path_w.as_ptr()),
        PCWSTR::null(),
        PCWSTR::null(),
        std::ptr::null(),
        WINHTTP_FLAG_SECURE,
    );
    if request.is_null() {
        return Err("WinHttpOpenRequest failed".into());
    }
    let request_guard = WinHttpGuard(request);

    // Strictly forbid HTTPS -> HTTP downgrade redirects
    let redir_policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP;
    WinHttpSetOption(
        Some(request),
        WINHTTP_OPTION_REDIRECT_POLICY,
        Some(std::slice::from_raw_parts(
            &redir_policy as *const u32 as *const u8,
            std::mem::size_of::<u32>(),
        )),
    )
    .map_err(|e| format!("Failed to enforce HTTPS redirect policy: {}", e))?;

    let hdrs: Vec<u16> = "Accept: application/vnd.github+json, application/octet-stream\r\n"
        .encode_utf16()
        .collect();
    WinHttpSendRequest(request, Some(&hdrs), None, 0, 0, 0)
        .map_err(|e| format!("Network request failed: {}", e))?;
    WinHttpReceiveResponse(request, std::ptr::null_mut())
        .map_err(|e| format!("Network response failed: {}", e))?;

    let mut status_code: u32 = 0;
    let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
    let mut header_idx: u32 = 0;
    WinHttpQueryHeaders(
        request,
        WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
        PCWSTR::null(),
        Some(&mut status_code as *mut u32 as *mut c_void),
        &mut status_len,
        &mut header_idx,
    )
    .map_err(|e| format!("Query status failed: {}", e))?;

    if status_code != 200 {
        return Err(format!("HTTP {}", status_code));
    }

    let mut content_len: u32 = 0;
    let mut cl_size: u32 = std::mem::size_of::<u32>() as u32;
    let mut cl_idx: u32 = 0;
    let total_len = if WinHttpQueryHeaders(
        request,
        WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
        PCWSTR::null(),
        Some(&mut content_len as *mut u32 as *mut c_void),
        &mut cl_size,
        &mut cl_idx,
    )
    .is_ok()
    {
        content_len as u64
    } else {
        0
    };

    Ok(HttpsRequest {
        request: request_guard,
        _connect: connect_guard,
        _session: session_guard,
        content_len: total_len,
    })
}

fn winhttp_get_bytes(url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    unsafe {
        let req = open_https_request(url)?;
        let mut out = Vec::with_capacity((req.content_len as usize).min(max_bytes).min(256 * 1024));
        let mut buf = [0u8; 16384];
        loop {
            let mut avail: u32 = 0;
            WinHttpQueryDataAvailable(req.request.0, &mut avail)
                .map_err(|e| format!("Read check failed: {}", e))?;
            if avail == 0 {
                break;
            }
            let to_read = (avail as usize).min(buf.len()) as u32;
            let mut read_now: u32 = 0;
            WinHttpReadData(
                req.request.0,
                buf.as_mut_ptr() as *mut c_void,
                to_read,
                &mut read_now,
            )
            .map_err(|e| format!("Read failed: {}", e))?;
            if read_now == 0 {
                break;
            }
            if out.len().saturating_add(read_now as usize) > max_bytes {
                return Err("Response exceeded maximum allowed size".into());
            }
            out.extend_from_slice(&buf[..read_now as usize]);
        }
        Ok(out)
    }
}

fn winhttp_download_to_file_with_sha256<F>(
    url: &str,
    dst: &PathBuf,
    fallback_total: u64,
    mut on_progress: F,
) -> Result<String, String>
where
    F: FnMut(u64, u64),
{
    unsafe {
        let req = open_https_request(url)?;
        let hdr_len = req.content_len;
        let total = if hdr_len > 0 { hdr_len } else { fallback_total };
        let mut file = File::create(dst).map_err(|e| format!("Create file failed: {}", e))?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 32768];
        let mut downloaded: u64 = 0;
        let max_size: u64 = 200 * 1024 * 1024; // 200 MB sanity ceiling

        loop {
            let mut avail: u32 = 0;
            WinHttpQueryDataAvailable(req.request.0, &mut avail)
                .map_err(|e| format!("Download read check failed: {}", e))?;
            if avail == 0 {
                break;
            }
            let to_read = (avail as usize).min(buf.len()) as u32;
            let mut read_now: u32 = 0;
            WinHttpReadData(
                req.request.0,
                buf.as_mut_ptr() as *mut c_void,
                to_read,
                &mut read_now,
            )
            .map_err(|e| format!("Download read failed: {}", e))?;
            if read_now == 0 {
                break;
            }
            downloaded = downloaded.saturating_add(read_now as u64);
            if downloaded > max_size {
                return Err("Downloaded file exceeded safety limit".into());
            }
            let chunk = &buf[..read_now as usize];
            file.write_all(chunk)
                .map_err(|e| format!("Write file failed: {}", e))?;
            hasher.update(chunk);
            on_progress(downloaded, total.max(downloaded));
        }
        file.flush().map_err(|e| format!("Flush file failed: {}", e))?;
        if downloaded == 0 {
            return Err("Downloaded file was empty".into());
        }
        if hdr_len > 0 && downloaded != hdr_len {
            return Err(format!(
                "Incomplete download ({} / {} bytes)",
                downloaded, hdr_len
            ));
        }
        Ok(hasher.finalize_hex())
    }
}

// =========================================================================
// Lightweight O(N) GitHub Release JSON Parser (with UTF-16 surrogate pairs)
// =========================================================================

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

fn parse_hex4(b: &[u8], start: usize) -> Option<u16> {
    let slice = b.get(start..start + 4)?;
    let s = std::str::from_utf8(slice).ok()?;
    u16::from_str_radix(s, 16).ok()
}

fn parse_json_string(b: &[u8], start: usize) -> Option<(String, usize)> {
    if b.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    let mut span_start = i;
    let mut out = String::new();
    while i < b.len() {
        let c = b[i];
        if c == b'"' {
            if i > span_start {
                out.push_str(std::str::from_utf8(&b[span_start..i]).ok()?);
            }
            return Some((out, i + 1));
        }
        if c == b'\\' {
            if i > span_start {
                out.push_str(std::str::from_utf8(&b[span_start..i]).ok()?);
            }
            i += 1;
            if i >= b.len() {
                return None;
            }
            match b[i] {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'b' => out.push('\x08'),
                b'f' => out.push('\x0C'),
                b'u' => {
                    if let Some(code) = parse_hex4(b, i + 1) {
                        i += 4;
                        if (0xD800..=0xDBFF).contains(&code)
                            && b.get(i + 1) == Some(&b'\\')
                            && b.get(i + 2) == Some(&b'u')
                        {
                            if let Some(low) = parse_hex4(b, i + 3) {
                                if (0xDC00..=0xDFFF).contains(&low) {
                                    let combined = 0x10000
                                        + (((code as u32) - 0xD800) << 10)
                                        + ((low as u32) - 0xDC00);
                                    if let Some(ch) = char::from_u32(combined) {
                                        out.push(ch);
                                    }
                                    i += 6;
                                }
                            }
                        } else if let Some(ch) = char::from_u32(code as u32) {
                            out.push(ch);
                        }
                    }
                }
                other => out.push(other as char),
            }
            i += 1;
            span_start = i;
        } else {
            i += 1;
        }
    }
    None
}

fn skip_json_value(b: &[u8], start: usize) -> Option<usize> {
    let i = skip_ws(b, start);
    if i >= b.len() {
        return None;
    }
    match b[i] {
        b'"' => parse_json_string(b, i).map(|(_, next)| next),
        b'{' => {
            let mut p = skip_ws(b, i + 1);
            if b.get(p) == Some(&b'}') {
                return Some(p + 1);
            }
            loop {
                let (_, after_k) = parse_json_string(b, p)?;
                p = skip_ws(b, after_k);
                if b.get(p) != Some(&b':') {
                    return None;
                }
                p = skip_json_value(b, p + 1)?;
                p = skip_ws(b, p);
                match b.get(p) {
                    Some(b',') => p = skip_ws(b, p + 1),
                    Some(b'}') => return Some(p + 1),
                    _ => return None,
                }
            }
        }
        b'[' => {
            let mut p = skip_ws(b, i + 1);
            if b.get(p) == Some(&b']') {
                return Some(p + 1);
            }
            loop {
                p = skip_json_value(b, p)?;
                p = skip_ws(b, p);
                match b.get(p) {
                    Some(b',') => p = skip_ws(b, p + 1),
                    Some(b']') => return Some(p + 1),
                    _ => return None,
                }
            }
        }
        _ => {
            let mut p = i;
            while p < b.len() && !matches!(b[p], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                p += 1;
            }
            Some(p)
        }
    }
}

fn parse_json_u64(b: &[u8], start: usize) -> Option<(u64, usize)> {
    let i = skip_ws(b, start);
    let mut p = i;
    while p < b.len() && b[p].is_ascii_digit() {
        p += 1;
    }
    if p == i {
        return None;
    }
    let val = std::str::from_utf8(&b[i..p]).ok()?.parse::<u64>().ok()?;
    Some((val, p))
}

fn parse_asset_object(b: &[u8], start: usize) -> Option<(ReleaseAsset, usize)> {
    let mut p = skip_ws(b, start);
    if b.get(p) != Some(&b'{') {
        return None;
    }
    p = skip_ws(b, p + 1);
    let mut name = String::new();
    let mut url = String::new();
    let mut size: u64 = 0;

    if b.get(p) == Some(&b'}') {
        return Some((
            ReleaseAsset {
                name,
                download_url: url,
                size,
            },
            p + 1,
        ));
    }

    loop {
        let (key, after_k) = parse_json_string(b, p)?;
        p = skip_ws(b, after_k);
        if b.get(p) != Some(&b':') {
            return None;
        }
        p = skip_ws(b, p + 1);
        match key.as_str() {
            "name" => {
                if let Some((v, next)) = parse_json_string(b, p) {
                    name = v;
                    p = next;
                } else {
                    p = skip_json_value(b, p)?;
                }
            }
            "browser_download_url" => {
                if let Some((v, next)) = parse_json_string(b, p) {
                    url = v;
                    p = next;
                } else {
                    p = skip_json_value(b, p)?;
                }
            }
            "size" => {
                if let Some((v, next)) = parse_json_u64(b, p) {
                    size = v;
                    p = next;
                } else {
                    p = skip_json_value(b, p)?;
                }
            }
            _ => {
                p = skip_json_value(b, p)?;
            }
        }
        p = skip_ws(b, p);
        match b.get(p) {
            Some(b',') => p = skip_ws(b, p + 1),
            Some(b'}') => {
                return Some((
                    ReleaseAsset {
                        name,
                        download_url: url,
                        size,
                    },
                    p + 1,
                ));
            }
            _ => return None,
        }
    }
}

pub fn parse_github_release_json(json: &str, current_version: &str) -> Option<ReleaseInfo> {
    let b = json.as_bytes();
    let mut p = skip_ws(b, 0);
    if b.get(p) != Some(&b'{') {
        return None;
    }
    p = skip_ws(b, p + 1);

    let mut tag_name = String::new();
    let mut html_url = RELEASES_PAGE_URL.to_string();
    let mut body = String::new();
    let mut assets: Vec<ReleaseAsset> = Vec::new();

    if b.get(p) != Some(&b'}') {
        loop {
            let (key, after_k) = parse_json_string(b, p)?;
            p = skip_ws(b, after_k);
            if b.get(p) != Some(&b':') {
                return None;
            }
            p = skip_ws(b, p + 1);
            match key.as_str() {
                "tag_name" => {
                    if let Some((v, next)) = parse_json_string(b, p) {
                        tag_name = v;
                        p = next;
                    } else {
                        p = skip_json_value(b, p)?;
                    }
                }
                "html_url" => {
                    if let Some((v, next)) = parse_json_string(b, p) {
                        if v.starts_with("https://") {
                            html_url = v;
                        }
                        p = next;
                    } else {
                        p = skip_json_value(b, p)?;
                    }
                }
                "body" => {
                    if let Some((v, next)) = parse_json_string(b, p) {
                        body = v;
                        p = next;
                    } else {
                        p = skip_json_value(b, p)?;
                    }
                }
                "assets" if b.get(p) == Some(&b'[') => {
                    p = skip_ws(b, p + 1);
                    if b.get(p) == Some(&b']') {
                        p += 1;
                    } else {
                        loop {
                            if let Some((asset, next)) = parse_asset_object(b, p) {
                                if is_safe_asset_filename(&asset.name)
                                    && asset.download_url.starts_with("https://")
                                {
                                    assets.push(asset);
                                }
                                p = next;
                            } else {
                                p = skip_json_value(b, p)?;
                            }
                            p = skip_ws(b, p);
                            match b.get(p) {
                                Some(b',') => p = skip_ws(b, p + 1),
                                Some(b']') => {
                                    p += 1;
                                    break;
                                }
                                _ => return None,
                            }
                        }
                    }
                }
                _ => {
                    p = skip_json_value(b, p)?;
                }
            }
            p = skip_ws(b, p);
            match b.get(p) {
                Some(b',') => p = skip_ws(b, p + 1),
                Some(b'}') => break,
                _ => return None,
            }
        }
    }

    if tag_name.is_empty() {
        return None;
    }

    let version = tag_name.trim_start_matches(['v', 'V']).to_string();
    let is_newer = is_newer_version(&tag_name, current_version);

    let installer_asset = assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("ReplayRS-Setup.exe"))
        .or_else(|| assets.iter().find(|a| a.name.to_ascii_lowercase().ends_with(".exe")))
        .cloned();

    let arch_needle = if cfg!(target_arch = "x86") {
        "win86"
    } else {
        "win64"
    };
    let portable_asset = assets
        .iter()
        .find(|a| {
            let low = a.name.to_ascii_lowercase();
            low.ends_with(".zip") && low.contains(arch_needle)
        })
        .or_else(|| assets.iter().find(|a| a.name.to_ascii_lowercase().ends_with(".zip")))
        .cloned();

    let sha256sums_url = assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        .map(|a| a.download_url.clone());

    let notes_preview: String = body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("---"))
        .take(5)
        .collect::<Vec<_>>()
        .join("\n");

    Some(ReleaseInfo {
        tag_name,
        version,
        html_url,
        notes_preview,
        installer_asset,
        portable_asset,
        sha256sums_url,
        is_newer,
    })
}

pub fn parse_sha256sums(content: &str, filename: &str) -> Option<String> {
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let (Some(hash), Some(raw_name)) = (parts.next(), parts.next()) else {
            continue;
        };
        let name = raw_name.trim_start_matches('*');
        if name.eq_ignore_ascii_case(filename)
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

// =========================================================================
// Pure-Rust Streaming FIPS-180-4 SHA-256 (~120 bytes RAM, zero dependencies)
// =========================================================================

pub struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];

    pub fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn compress(h: &mut [u32; 8], chunk: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            if data.len() < need {
                self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
                self.buf_len += data.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&data[..need]);
            let block = self.buf;
            Self::compress(&mut self.h, &block);
            self.buf_len = 0;
            data = &data[need..];
        }
        let mut chunks = data.chunks_exact(64);
        for chunk in &mut chunks {
            let block: &[u8; 64] = chunk.try_into().unwrap();
            Self::compress(&mut self.h, block);
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    pub fn finalize_hex(mut self) -> String {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            Self::compress(&mut self.h, &block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.h, &block);

        let mut hex = String::with_capacity(64);
        for word in self.h {
            hex.push_str(&format!("{:08x}", word));
        }
        hex
    }
}

#[cfg(test)]
pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize_hex()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_v_prefix_and_multidigit() {
        assert!(is_newer_version("v2.1.0", "2.0.2"));
        assert!(is_newer_version("v2.10.0", "2.9.9"));
        assert!(!is_newer_version("v2.0.2", "2.0.2"));
        assert!(!is_newer_version("v2.0.1", "2.0.2"));
        assert!(!is_newer_version("invalid", "2.0.2"));
    }

    #[test]
    fn sha256_matches_nist_test_vectors_and_streaming() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let msg = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        let mut h = Sha256::new();
        for chunk in msg.chunks(7) {
            h.update(chunk);
        }
        assert_eq!(
            h.finalize_hex(),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn parse_github_release_json_extracts_assets_surrogates_and_rejects_traversal() {
        let sample = r###"{
            "tag_name": "v2.1.1",
            "html_url": "https://github.com/Warabimochiy/ReplayRS/releases/tag/v2.1.1",
            "body": "## ReplayRS v2.1.1 \uD83D\uDE80\n- Smooth frame pacing",
            "assets": [
                {"name": "..\\evil.exe", "size": 100, "browser_download_url": "https://github.com/evil.exe"},
                {"name": "ReplayRS-Setup.exe", "size": 5800000, "browser_download_url": "https://github.com/Warabimochiy/ReplayRS/releases/download/v2.1.1/ReplayRS-Setup.exe"},
                {"name": "ReplayRS-v2.1.1-win64-portable.zip", "size": 2500000, "browser_download_url": "https://github.com/Warabimochiy/ReplayRS/releases/download/v2.1.1/ReplayRS-v2.1.1-win64-portable.zip"},
                {"name": "ReplayRS-v2.1.1-win86-portable.zip", "size": 2490000, "browser_download_url": "https://github.com/Warabimochiy/ReplayRS/releases/download/v2.1.1/ReplayRS-v2.1.1-win86-portable.zip"},
                {"name": "SHA256SUMS.txt", "size": 290, "browser_download_url": "https://github.com/Warabimochiy/ReplayRS/releases/download/v2.1.1/SHA256SUMS.txt"}
            ]
        }"###;
        let info = parse_github_release_json(sample, "2.1.0").expect("parse release json");
        assert_eq!(info.tag_name, "v2.1.1");
        assert!(info.is_newer);
        assert!(info.notes_preview.contains('🚀'));
        assert_eq!(info.installer_asset.as_ref().unwrap().name, "ReplayRS-Setup.exe");
        assert!(info.portable_asset.is_some());
        assert!(info.sha256sums_url.unwrap().ends_with("SHA256SUMS.txt"));
        assert!(!is_safe_asset_filename("..\\evil.exe"));
        assert!(!is_safe_asset_filename("dir/ReplayRS-Setup.exe"));
        assert!(is_safe_asset_filename("ReplayRS-Setup.exe"));
    }

    #[test]
    fn parse_sha256sums_skips_blank_and_comment_lines() {
        let sums = "\n# SHA-256 checksums\n\n415d4d9e3c6a1ecf79b191fd9f467c01f3bdcf14f6d759d3610a68620720ab0d  ReplayRS-Setup.exe\n1abe06fe9762f387d3d46084418124f33db93d79fe9cd9d860f0481074cb6e7f  *ReplayRS-v2.0.2-win64-portable.zip\n";
        assert_eq!(
            parse_sha256sums(sums, "ReplayRS-Setup.exe").as_deref(),
            Some("415d4d9e3c6a1ecf79b191fd9f467c01f3bdcf14f6d759d3610a68620720ab0d")
        );
        assert_eq!(
            parse_sha256sums(sums, "ReplayRS-v2.0.2-win64-portable.zip").as_deref(),
            Some("1abe06fe9762f387d3d46084418124f33db93d79fe9cd9d860f0481074cb6e7f")
        );
        assert!(parse_sha256sums(sums, "missing.exe").is_none());
    }

    #[test]
    #[ignore]
    fn net_e2e_winhttp_github_latest_release_check() {
        match check_latest_release() {
            UpdateCheckOutcome::UpToDate(info) | UpdateCheckOutcome::UpdateAvailable(info) => {
                println!(
                    "Live WinHTTP GitHub check OK: tag={} ver={} newer={} installer={:?} sums={:?}",
                    info.tag_name,
                    info.version,
                    info.is_newer,
                    info.installer_asset.as_ref().map(|a| (&a.name, a.size)),
                    info.sha256sums_url.is_some()
                );
                assert!(!info.tag_name.is_empty());
                assert!(info.installer_asset.is_some());
                assert!(info.sha256sums_url.is_some());
            }
            UpdateCheckOutcome::Failed(e) => panic!("Live WinHTTP check failed: {}", e),
        }
    }
}
