use std::ffi::OsStr;
use std::path::Path;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
};

/// Detect the active foreground application/game name for per-app folder sorting.
/// Pure read-only Win32 metadata lookup — never attaches to or injects into any process.
pub fn detect_foreground_app_name() -> String {
    unsafe { detect_app_name_for_hwnd(GetForegroundWindow()) }
}

/// Detect the friendly application/game name for a specific window handle.
pub fn detect_app_name_for_hwnd(hwnd: HWND) -> String {
    unsafe {
        if hwnd.0.is_null() {
            return "Desktop".to_string();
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
                return "Desktop".to_string();
            }
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return "Desktop".to_string();
        }

        let exe_path = query_process_exe_path(pid);
        let exe_stem = exe_path
            .as_deref()
            .and_then(|p| Path::new(p).file_stem())
            .and_then(OsStr::to_str)
            .unwrap_or("")
            .to_string();

        let stem_lower = exe_stem.to_lowercase();
        if stem_lower.is_empty()
            || matches!(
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
            )
        {
            // For UWP apps hosted inside ApplicationFrameHost, prefer window title
            if stem_lower == "applicationframehost" {
                if let Some(title) = get_clean_window_title(hwnd) {
                    return sanitize_folder_name(&title);
                }
            }
            return "Desktop".to_string();
        }

        // 1. Friendly override map for common games & engines whose exe/PE names are generic
        if let Some(mapped) = known_friendly_name(&stem_lower) {
            return mapped.to_string();
        }

        // 2. PE FileVersionInfo ProductName / FileDescription (skip generic engine placeholders)
        if let Some(ref full_path) = exe_path {
            if let Some(pe_name) = query_pe_display_name(full_path) {
                if !is_generic_engine_name(&pe_name) {
                    let clean = sanitize_folder_name(&pe_name);
                    if !clean.is_empty() {
                        return clean;
                    }
                }
            }
        }

        // 3. Foreground Window Title (great for Unreal/Unity games whose exe is *-Win64-Shipping)
        if let Some(title) = get_clean_window_title(hwnd) {
            let clean = sanitize_folder_name(&title);
            if !clean.is_empty() {
                return clean;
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
            "Desktop".to_string()
        } else {
            clean_stem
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
        query_process_exe_path(pid)
            .as_deref()
            .and_then(|p| Path::new(p).file_stem())
            .and_then(OsStr::to_str)
            .unwrap_or("")
            .to_string()
    }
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
        "7daystodie" => "7 Days to Die",
        "gta5" | "gta5_enhanced" | "playgtav" => "Grand Theft Auto V",
        "cs2" => "Counter-Strike 2",
        "fortniteclient-win64-shipping" => "Fortnite",
        "league of legends" => "League of Legends",
        "eldenring" => "ELDEN RING",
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
}
