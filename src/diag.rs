use crate::config;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

const MAX_LOG_BYTES: u64 = 512 * 1024;
static LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn log_path() -> PathBuf {
    config::config_dir().join("diagnostic.log")
}

pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        log_line("PANIC", "panic", &format!("{} at {}", payload, loc));
    }));
}

pub fn log_info(tag: &str, msg: &str) {
    log_line("INFO", tag, msg);
}

pub fn log_warn(tag: &str, msg: &str) {
    log_line("WARN", tag, msg);
}

pub fn log_error(tag: &str, msg: &str) {
    log_line("ERROR", tag, msg);
}

fn log_line(level: &str, tag: &str, msg: &str) {
    let Ok(_guard) = LOG_LOCK.lock() else {
        return;
    };
    let dir = config::config_dir();
    let _ = fs::create_dir_all(&dir);
    let path = log_path();

    // Rotate/truncate cleanly if file exceeds 512KB (keep newest half, strictly UTF-8 char-boundary safe)
    rotate_log_if_needed(&path, MAX_LOG_BYTES);

    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    let clean_msg = msg.replace(['\r', '\n'], " ");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "[{}] [{}] [{}] {}", ts, level, tag, clean_msg);
    }
}

fn rotate_log_if_needed(path: &std::path::Path, max_bytes: u64) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if meta.len() <= max_bytes {
        return;
    }
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    let mut keep_from = content.len() / 2;
    while keep_from < content.len() && !content.is_char_boundary(keep_from) {
        keep_from += 1;
    }
    let cut = content[keep_from..]
        .find('\n')
        .map(|idx| keep_from + idx + 1)
        .unwrap_or(keep_from);
    let _ = fs::write(path, &content[cut..]);
}

pub fn read_recent_logs(max_lines: usize) -> Vec<String> {
    let Ok(_guard) = LOG_LOCK.lock() else {
        return Vec::new();
    };
    let Ok(text) = fs::read_to_string(log_path()) else {
        return Vec::new();
    };
    let lines: Vec<String> = text.lines().map(|s| s.to_string()).collect();
    if lines.len() <= max_lines {
        lines
    } else {
        lines[lines.len() - max_lines..].to_vec()
    }
}

pub fn clear_logs() -> Result<(), String> {
    let Ok(_guard) = LOG_LOCK.lock() else {
        return Err("Log lock poisoned".to_string());
    };
    let path = log_path();
    if path.exists() {
        fs::write(&path, "").map_err(|e| format!("{}", e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotate_log_handles_multibyte_japanese_safely() {
        let tmp = std::env::temp_dir().join("replayrs_diag_utf8_test.log");
        let line = "[2026-12-16 03:15:19.687] [INFO] [audio_sys] スピーカー再検出テスト\n";
        let mut content = String::new();
        while content.len() <= 8192 {
            content.push_str(line);
        }
        // Shift length so content.len()/2 specifically lands mid-UTF-8 character
        for pad in 0..240 {
            let mut s = content.clone();
            for _ in 0..pad {
                s.push('a');
            }
            if !s.is_char_boundary(s.len() / 2) {
                fs::write(&tmp, &s).unwrap();
                rotate_log_if_needed(&tmp, 4096);
                let after = fs::read_to_string(&tmp).expect("valid utf8 after rotation");
                assert!(after.len() < s.len());
                assert!(!after.is_empty());
                let _ = fs::remove_file(&tmp);
                return;
            }
        }
        panic!("Failed to construct mid-char UTF-8 boundary test case");
    }
}
