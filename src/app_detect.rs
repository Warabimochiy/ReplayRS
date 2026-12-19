use std::collections::HashMap;
use std::ffi::{c_void, OsStr};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
};

/// Capture the current foreground window handle without performing any disk or PE I/O.
/// Ideal for calling synchronously on `WM_HOTKEY` before handing resolution off to a worker thread.
pub fn capture_foreground_hwnd() -> isize {
    unsafe { GetForegroundWindow().0 as isize }
}

/// Detect the friendly application/game name for a raw HWND value (captured earlier).
pub fn detect_app_name_for_raw_hwnd(raw_hwnd: isize) -> String {
    detect_app_name_for_hwnd(HWND(raw_hwnd as *mut c_void))
}

/// Detect the active foreground application/game name for per-app folder sorting.
/// Pure read-only Win32 metadata lookup — never attaches to or injects into any process.
pub fn detect_foreground_app_name() -> String {
    unsafe { detect_app_name_for_hwnd(GetForegroundWindow()) }
}

/// Detect the friendly application/game name for a specific window handle.
pub fn detect_app_name_for_hwnd(hwnd: HWND) -> String {
    detect_window_exe_and_app_name(hwnd).1
}

/// Resolve both `(exe_stem, friendly_app_name)` for a window handle in a single process query.
pub fn detect_window_exe_and_app_name(hwnd: HWND) -> (String, String) {
    unsafe {
        if hwnd.0.is_null() {
            return (String::new(), "Desktop".to_string());
        }

        // Check shell/desktop window classes first
        let mut cls_buf = [0u16; 128];
        let cls_len = GetClassNameW(hwnd, &mut cls_buf);
        if cls_len > 0 {
            let cls = String::from_utf16_lossy(&cls_buf[..cls_len as usize]);
            if matches!(
                cls.as_str(),
                "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "NotifyIconOverflowWindow"
            ) {
                return (String::new(), "Desktop".to_string());
            }
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return (String::new(), "Desktop".to_string());
        }

        let (exe_path, is_win32_path) = query_process_image_path_any(pid);
        let exe_stem = exe_path
            .as_deref()
            .and_then(|p| Path::new(p).file_stem())
            .and_then(OsStr::to_str)
            .unwrap_or("")
            .to_string();

        let stem_lower = exe_stem.to_lowercase();
        if matches!(
            stem_lower.as_str(),
            "explorer"
                | "searchhost"
                | "startmenuexperiencehost"
                | "shellexperiencehost"
                | "replayrs"
                | "replay_rs"
                | "amdreplayrs"
                | "amd_replay"
                | "applicationframehost"
        ) {
            // For UWP apps hosted inside ApplicationFrameHost, prefer window title
            if stem_lower == "applicationframehost" {
                if let Some(title) = get_clean_window_title(hwnd) {
                    return (exe_stem, sanitize_folder_name(&title));
                }
            }
            return (exe_stem, "Desktop".to_string());
        }

        // Anti-cheat protected games (BattlEye / Vanguard / EAC) may deny process path queries;
        // fall back cleanly to window title instead of silently mislabeling as "Desktop".
        if stem_lower.is_empty() {
            if let Some(title) = get_clean_window_title(hwnd) {
                let clean = sanitize_folder_name(&title);
                if !clean.is_empty() {
                    return (exe_stem, clean);
                }
            }
            return (exe_stem, "Desktop".to_string());
        }

        // 1. Friendly override map for common games & engines whose exe/PE names are generic
        if let Some(mapped) = known_friendly_name(&stem_lower) {
            return (exe_stem, mapped.to_string());
        }

        // 2. Cached PE FileVersionInfo ProductName / FileDescription (skip generic engine placeholders)
        if is_win32_path {
            if let Some(ref full_path) = exe_path {
                if let Some(pe_name) = query_pe_display_name_cached(full_path) {
                    if !is_generic_engine_name(&pe_name) {
                        let clean = sanitize_folder_name(&pe_name);
                        if !clean.is_empty() {
                            return (exe_stem, clean);
                        }
                    }
                }
            }
        }

        // 3. Foreground Window Title (great for Unreal/Unity games whose exe is *-Win64-Shipping)
        if let Some(title) = get_clean_window_title(hwnd) {
            let clean = sanitize_folder_name(&title);
            if !clean.is_empty() {
                return (exe_stem, clean);
            }
        }

        // 4. Fallback to cleaned executable stem
        let clean_stem = sanitize_folder_name(
            exe_stem
                .trim_end_matches("-Win64-Shipping")
                .trim_end_matches("-Win64-Test")
                .trim_end_matches("_x64"),
        );
        if clean_stem.is_empty() {
            (exe_stem, "Desktop".to_string())
        } else {
            (exe_stem, clean_stem)
        }
    }
}

/// Query lowercase-preserved executable file stem for a given window handle.
pub fn query_hwnd_exe_stem(hwnd: HWND) -> String {
    unsafe {
        if hwnd.0.is_null() {
            return String::new();
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return String::new();
        }
        query_process_image_path_any(pid)
            .0
            .as_deref()
            .and_then(|p| Path::new(p).file_stem())
            .and_then(OsStr::to_str)
            .unwrap_or("")
            .to_string()
    }
}

/// Returns `(Some(path), is_win32_path)`.
/// Tries standard Win32 `OpenProcess` + `QueryFullProcessImageNameW` first, then falls back to
/// `NtQuerySystemInformation(SystemProcessIdInformation = 88)` which requires NO process handle
/// and succeeds on BattlEye / EAC / Vanguard protected fullscreen games like PUBG (`TslGame.exe`).
unsafe fn query_process_image_path_any(pid: u32) -> (Option<String>, bool) {
    if let Some(win32) = query_process_exe_path(pid) {
        return (Some(win32), true);
    }
    if let Some(nt) = query_process_image_path_nt(pid) {
        return (Some(nt), false);
    }
    (None, false)
}

unsafe fn query_process_exe_path(pid: u32) -> Option<String> {
    let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let mut buf = [0u16; 1024];
    let mut size = buf.len() as u32;
    let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut size);
    let _ = CloseHandle(h);
    if ok.is_ok() && size > 0 {
        Some(String::from_utf16_lossy(&buf[..size as usize]))
    } else {
        None
    }
}

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

#[repr(C)]
struct SystemProcessIdInformation {
    process_id: usize,
    image_name: UnicodeString,
}

type FnNtQuerySystemInformation =
    unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32;

static NT_QUERY_SYS_INFO: OnceLock<Option<FnNtQuerySystemInformation>> = OnceLock::new();

fn load_nt_query_system_information() -> Option<FnNtQuerySystemInformation> {
    *NT_QUERY_SYS_INFO.get_or_init(|| unsafe {
        let dll: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
        let hmod = GetModuleHandleW(PCWSTR(dll.as_ptr())).ok()?;
        let proc = GetProcAddress(hmod, windows::core::s!("NtQuerySystemInformation"))?;
        Some(std::mem::transmute(proc))
    })
}

/// Handle-less kernel process image path lookup (`SystemProcessIdInformation = 88`).
/// Pure read-only query; never opens a handle to the target process.
unsafe fn query_process_image_path_nt(pid: u32) -> Option<String> {
    const SYSTEM_PROCESS_ID_INFORMATION: u32 = 88;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004u32 as i32;

    let nt_query = load_nt_query_system_information()?;
    let mut buf = vec![0u16; 512];
    for _ in 0..2 {
        let mut info = SystemProcessIdInformation {
            process_id: pid as usize,
            image_name: UnicodeString {
                length: 0,
                maximum_length: (buf.len() * 2).min(u16::MAX as usize) as u16,
                buffer: buf.as_mut_ptr(),
            },
        };
        let mut ret_len = 0u32;
        let status = nt_query(
            SYSTEM_PROCESS_ID_INFORMATION,
            &mut info as *mut SystemProcessIdInformation as *mut c_void,
            std::mem::size_of::<SystemProcessIdInformation>() as u32,
            &mut ret_len,
        );
        if status >= 0 && info.image_name.length >= 2 {
            let chars = (info.image_name.length as usize / 2).min(buf.len());
            let s = String::from_utf16_lossy(&buf[..chars]);
            let trimmed = s.trim_matches('\0');
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
            return None;
        }
        if status == STATUS_INFO_LENGTH_MISMATCH && info.image_name.maximum_length > 0 {
            let needed = (info.image_name.maximum_length as usize / 2) + 8;
            buf.resize(needed.min(4096), 0);
        } else {
            return None;
        }
    }
    None
}

static PE_NAME_CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();

unsafe fn query_pe_display_name_cached(exe_path: &str) -> Option<String> {
    let cache = PE_NAME_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(cached) = guard.get(exe_path) {
            return cached.clone();
        }
    }
    let resolved = query_pe_display_name(exe_path);
    if let Ok(mut guard) = cache.lock() {
        if guard.len() > 256 {
            guard.clear();
        }
        guard.insert(exe_path.to_string(), resolved.clone());
    }
    resolved
}

unsafe fn get_clean_window_title(hwnd: windows::Win32::Foundation::HWND) -> Option<String> {
    let mut buf = [0u16; 256];
    let len = GetWindowTextW(hwnd, &mut buf);
    if len <= 0 {
        return None;
    }
    let raw = String::from_utf16_lossy(&buf[..len as usize]);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Trim trailing browser/editor tab noise if very long
    let candidate = trimmed
        .split(" - ")
        .last()
        .unwrap_or(trimmed)
        .trim();
    let char_count = candidate.chars().count();
    let final_str = if (2..=48).contains(&char_count) {
        candidate
    } else {
        trimmed
    };
    Some(final_str.chars().take(48).collect())
}

unsafe fn query_pe_display_name(exe_path: &str) -> Option<String> {
    let wide_path: Vec<u16> = exe_path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut handle = 0u32;
    let size = GetFileVersionInfoSizeW(PCWSTR(wide_path.as_ptr()), Some(&mut handle));
    if size == 0 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    if GetFileVersionInfoW(
        PCWSTR(wide_path.as_ptr()),
        0,
        size,
        data.as_mut_ptr() as *mut _,
    )
    .is_err()
    {
        return None;
    }

    // Query translation table first
    let mut trans_ptr = std::ptr::null_mut();
    let mut trans_len = 0u32;
    let mut lang_cp_list = Vec::new();
    let trans_key: Vec<u16> = "\\VarFileInfo\\Translation\0".encode_utf16().collect();
    if VerQueryValueW(
        data.as_ptr() as *const _,
        PCWSTR(trans_key.as_ptr()),
        &mut trans_ptr,
        &mut trans_len,
    )
    .as_bool()
        && !trans_ptr.is_null()
        && trans_len >= 4
    {
        let pair = std::slice::from_raw_parts(trans_ptr as *const u16, 2);
        lang_cp_list.push(format!("{:04x}{:04x}", pair[0], pair[1]));
    }
    // Common fallbacks (US English Unicode / Japanese Unicode)
    lang_cp_list.push("040904b0".to_string());
    lang_cp_list.push("041104b0".to_string());
    lang_cp_list.push("000004b0".to_string());

    for lcp in lang_cp_list {
        for field in ["ProductName", "FileDescription"] {
            let sub: Vec<u16> = format!("\\StringFileInfo\\{}\\{}\0", lcp, field)
                .encode_utf16()
                .collect();
            let mut val_ptr = std::ptr::null_mut();
            let mut val_len = 0u32;
            if VerQueryValueW(
                data.as_ptr() as *const _,
                PCWSTR(sub.as_ptr()),
                &mut val_ptr,
                &mut val_len,
            )
            .as_bool()
                && !val_ptr.is_null()
                && val_len > 1
            {
                let slice = std::slice::from_raw_parts(val_ptr as *const u16, val_len as usize);
                let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                let s = String::from_utf16_lossy(&slice[..end]).trim().to_string();
                if !s.is_empty() && !is_generic_engine_name(&s) {
                    return Some(s);
                }
            }
        }
    }
    None
}

fn known_friendly_name(stem_lower: &str) -> Option<&'static str> {
    Some(match stem_lower {
        "tslgame" | "tslgame_be" | "pubg" => "PUBG BATTLEGROUNDS",
        "valorant-win64-shipping" | "valorant" => "VALORANT",
        "overwatch" => "Overwatch 2",
        "r5apex" | "r5apex_dx12" => "Apex Legends",
        "rustclient" | "rust" => "Rust",
        "escapefromtarkov" | "escapefromtarkov_be" => "Escape from Tarkov",
        "rainbowsix" | "rainbowsix_vulkan" | "rainbowsix_be" => "Rainbow Six Siege",
        "streetfighter6" => "Street Fighter 6",
        "monsterhunterwilds" => "Monster Hunter Wilds",
        "monsterhunterrise" => "Monster Hunter Rise",
        "rocketleague" => "Rocket League",
        "fpsaimtrainer-win64-shipping" | "fpsaimtrainer" => "KovaaK's",
        "openvaim" => "openVaim",
        "7daystodie" => "7 Days to Die",
        "gta5" | "gta5_enhanced" | "playgtav" => "Grand Theft Auto V",
        "cs2" => "Counter-Strike 2",
        "fortniteclient-win64-shipping" => "Fortnite",
        "league of legends" => "League of Legends",
        "eldenring" => "ELDEN RING",
        "marvel-win64-shipping" => "Marvel Rivals",
        "deltaforceclient-win64-shipping" => "Delta Force",
        "helldivers2" => "HELLDIVERS 2",
        "cyberpunk2077" => "Cyberpunk 2077",
        "destiny2" => "Destiny 2",
        "bf2042" => "Battlefield 2042",
        "genshinimpact" => "Genshin Impact",
        "starrail" => "Honkai Star Rail",
        "zenlesszonezero" => "Zenless Zone Zero",
        "client-win64-shipping" => return None, // generic UE shipping name -> defer to PE/title
        "nightreign" | "start_protected_game" => return None, // defer to window title
        "vrchat" => "VRChat",
        "musedash" => "Muse Dash",
        "javaw" | "minecraft.windows" => "Minecraft",
        "brave" => "Brave",
        "chrome" => "Google Chrome",
        "msedge" => "Microsoft Edge",
        "firefox" => "Firefox",
        "discord" | "discordcanary" | "discordptb" | "discorddevelopment" => "Discord",
        _ => return None,
    })
}

fn is_generic_engine_name(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    lower.is_empty()
        || lower.contains("unreal engine")
        || lower.contains("unrealengine")
        || lower.contains("bootstrappackagedgame")
        || lower.contains("unityplayer")
        || lower.contains("microsoft") && lower.contains("windows") && lower.contains("operating system")
        || lower == "shootergame"
        || lower == "game"
        || lower == "application"
        || lower == "launcher"
}

pub fn sanitize_folder_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(
            ch,
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\r' | '\n' | '\t' | '™' | '®'
        ) {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    // Collapse repeated spaces and trim trailing spaces/dots (Windows restriction)
    let collapsed: String = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(|c| c == '.' || c == ' ');
    let limited: String = trimmed.chars().take(60).collect();
    let clean = limited.trim_matches(|c| c == '.' || c == ' ').to_string();
    if is_reserved_windows_name(&clean) {
        format!("{}_App", clean)
    } else {
        clean
    }
}

fn is_reserved_windows_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).trim().to_ascii_uppercase();
    matches!(
        base.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_guards_reserved_and_unicode() {
        assert_eq!(sanitize_folder_name("CON"), "CON_App");
        assert_eq!(sanitize_folder_name("nul.txt"), "nul.txt_App");
        assert_eq!(sanitize_folder_name("モンスターハンターライズ"), "モンスターハンターライズ");
        assert_eq!(sanitize_folder_name("Game: Name / Test... "), "Game Name Test");
    }

    #[test]
    fn nt_process_id_info_resolves_current_process_without_open_process() {
        let pid = std::process::id();
        let nt_path = unsafe { query_process_image_path_nt(pid) };
        let nt_str = nt_path.expect("NtQuerySystemInformation(88) should resolve current PID");
        assert!(
            nt_str.to_lowercase().ends_with(".exe"),
            "Expected .exe NT image path, got '{}'",
            nt_str
        );
        let (any_path, _) = unsafe { query_process_image_path_any(pid) };
        assert!(any_path.unwrap_or_default().to_lowercase().ends_with(".exe"));
        assert_eq!(known_friendly_name("tslgame"), Some("PUBG BATTLEGROUNDS"));
        assert!(is_generic_engine_name("Microsoft® Windows® Operating System"));
    }
}
