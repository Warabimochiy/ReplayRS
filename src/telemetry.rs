use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, INVALID_HANDLE_VALUE};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    TOKEN_USER,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const SHM_NAME: &str = "Local\\ReplayRS_Telemetry_V4";
const SHM_MAGIC: u32 = 0x5250_5253; // "RPRS"
const SHM_VERSION: u32 = 4;

const STR_TINY: usize = 64;
const STR_SMALL: usize = 160;
const STR_PATH: usize = 320;

#[repr(C)]
struct SharedTelemetryLayout {
    magic: AtomicU32,
    version: AtomicU32,
    seq: AtomicU32,
    running: AtomicU32,
    paused: AtomicU32,
    live_rec: AtomicU32,
    recovery_count: AtomicU32,
    audio_switch_count: AtomicU32,
    save_hotkey_ok: AtomicU32,
    quick_save_hotkey_ok: AtomicU32,
    record_hotkey_ok: AtomicU32,
    bookmark_hotkey_ok: AtomicU32,
    sys_peak_l_bits: AtomicU32,
    sys_peak_r_bits: AtomicU32,
    mic_peak_l_bits: AtomicU32,
    mic_peak_r_bits: AtomicU32,
    ui_heartbeat_ms: AtomicU64,
    live_rec_sec: AtomicU64,
    buffered_ms: AtomicU64,
    ram_kb: AtomicU64,
    frames: AtomicU64,
    dropped: AtomicU64,
    target: [u8; STR_SMALL],
    message: [u8; STR_SMALL],
    last_saved: [u8; STR_PATH],
    error: [u8; STR_SMALL],
    last_recovery: [u8; STR_SMALL],
    sys_audio_dev: [u8; STR_SMALL],
    mic_audio_dev: [u8; STR_SMALL],
    active_encoder: [u8; STR_SMALL],
    active_backend: [u8; STR_TINY],
    active_codec: [u8; STR_TINY],
}

#[derive(Debug, Clone)]
pub struct TelemetrySnapshot {
    pub running: bool,
    pub paused: bool,
    pub live_rec: bool,
    pub live_rec_sec: u64,
    pub buffered_sec: f64,
    pub ram_mb: f64,
    pub frames: u64,
    pub dropped: u64,
    pub recovery_count: u32,
    pub audio_switch_count: u32,
    pub save_hotkey_ok: bool,
    pub quick_save_hotkey_ok: bool,
    pub record_hotkey_ok: bool,
    pub bookmark_hotkey_ok: bool,
    pub target: String,
    pub message: String,
    pub last_saved: String,
    pub error: String,
    pub last_recovery: String,
    pub sys_audio_dev: String,
    pub mic_audio_dev: String,
    pub active_encoder: String,
    pub active_backend: String,
    pub active_codec: String,
}

impl Default for TelemetrySnapshot {
    fn default() -> Self {
        Self {
            running: false,
            paused: false,
            live_rec: false,
            live_rec_sec: 0,
            buffered_sec: 0.0,
            ram_mb: 0.0,
            frames: 0,
            dropped: 0,
            recovery_count: 0,
            audio_switch_count: 0,
            save_hotkey_ok: true,
            quick_save_hotkey_ok: true,
            record_hotkey_ok: true,
            bookmark_hotkey_ok: true,
            target: String::new(),
            message: String::new(),
            last_saved: String::new(),
            error: String::new(),
            last_recovery: String::new(),
            sys_audio_dev: String::new(),
            mic_audio_dev: String::new(),
            active_encoder: String::new(),
            active_backend: String::new(),
            active_codec: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AudioLevels {
    pub sys_l: f32,
    pub sys_r: f32,
    pub mic_l: f32,
    pub mic_r: f32,
}

pub struct SharedTelemetry {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    write_lock: Mutex<()>,
}

unsafe impl Send for SharedTelemetry {}
unsafe impl Sync for SharedTelemetry {}

/// RAII holder for a Win32 `LocalAlloc`-allocated `PSECURITY_DESCRIPTOR` built from SDDL.
struct SddlSecurityGuard {
    sd: PSECURITY_DESCRIPTOR,
}

impl SddlSecurityGuard {
    /// Build a restrictive DACL allowing full access ONLY to the current user's SID,
    /// Built-in Administrators (`BA`), and LocalSystem (`SY`). This allows an elevated daemon
    /// and a standard-user Settings UI belonging to the same interactive user to share telemetry
    /// while blocking other users and low-integrity sandboxes.
    unsafe fn current_user_dacl() -> Option<Self> {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return None;
        }
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed == 0 || needed > 4096 {
            let _ = CloseHandle(token);
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut _),
            needed,
            &mut needed,
        )
        .is_ok();
        let _ = CloseHandle(token);
        if !ok {
            return None;
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut sid_pwstr = PWSTR::null();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid_pwstr).is_err() || sid_pwstr.is_null() {
            return None;
        }
        let sid_str = sid_pwstr.to_string().ok();
        let _ = LocalFree(HLOCAL(sid_pwstr.0 as *mut _));
        let sid_str = sid_str?;

        let sddl = format!("D:P(A;;GA;;;{})(A;;GA;;;BA)(A;;GA;;;SY)", sid_str);
        let sddl_w: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_w.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .is_err()
            || sd.0.is_null()
        {
            return None;
        }
        Some(Self { sd })
    }

    fn as_security_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for SddlSecurityGuard {
    fn drop(&mut self) {
        if !self.sd.0.is_null() {
            unsafe {
                let _ = LocalFree(HLOCAL(self.sd.0));
            }
        }
    }
}

#[inline]
fn sanitize_unit_f32(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

impl SharedTelemetry {
    /// Create or open the pagefile-backed shared memory region (0 disk I/O) with an explicit
    /// current-user SDDL DACL (never NULL DACL).
    pub fn create_or_open() -> Option<Self> {
        unsafe {
            let name: Vec<u16> = SHM_NAME.encode_utf16().chain(std::iter::once(0)).collect();
            let size = std::mem::size_of::<SharedTelemetryLayout>() as u32;
            let sd_guard = SddlSecurityGuard::current_user_dacl();
            let sa_opt = sd_guard.as_ref().map(|g| g.as_security_attributes());
            let handle = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                sa_opt.as_ref().map(|sa| sa as *const SECURITY_ATTRIBUTES),
                PAGE_READWRITE,
                0,
                size,
                PCWSTR(name.as_ptr()),
            )
            .or_else(|_| {
                // Graceful fallback to default process DACL if SDDL mapping is rejected
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    None,
                    PAGE_READWRITE,
                    0,
                    size,
                    PCWSTR(name.as_ptr()),
                )
            })
            .ok()?;
            let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, size as usize);
            if view.Value.is_null() {
                let _ = CloseHandle(handle);
                return None;
            }
            let layout = &*(view.Value as *const SharedTelemetryLayout);
            if layout.magic.load(Ordering::Acquire) != SHM_MAGIC
                || layout.version.load(Ordering::Acquire) != SHM_VERSION
            {
                std::ptr::write_bytes(view.Value as *mut u8, 0, size as usize);
                layout.save_hotkey_ok.store(1, Ordering::Relaxed);
                layout.quick_save_hotkey_ok.store(1, Ordering::Relaxed);
                layout.record_hotkey_ok.store(1, Ordering::Relaxed);
                layout.bookmark_hotkey_ok.store(1, Ordering::Relaxed);
                layout.version.store(SHM_VERSION, Ordering::Relaxed);
                layout.magic.store(SHM_MAGIC, Ordering::Release);
            }
            Some(Self {
                handle,
                view,
                write_lock: Mutex::new(()),
            })
        }
    }

    /// Open an existing shared memory region from the Settings UI process.
    pub fn open_existing() -> Option<Self> {
        unsafe {
            let name: Vec<u16> = SHM_NAME.encode_utf16().chain(std::iter::once(0)).collect();
            let size = std::mem::size_of::<SharedTelemetryLayout>();
            let handle =
                OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, PCWSTR(name.as_ptr())).ok()?;
            let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, size);
            if view.Value.is_null() {
                let _ = CloseHandle(handle);
                return None;
            }
            let layout = &*(view.Value as *const SharedTelemetryLayout);
            if layout.magic.load(Ordering::Acquire) != SHM_MAGIC
                || layout.version.load(Ordering::Acquire) != SHM_VERSION
            {
                let _ = UnmapViewOfFile(view);
                let _ = CloseHandle(handle);
                return None;
            }
            Some(Self {
                handle,
                view,
                write_lock: Mutex::new(()),
            })
        }
    }

    fn layout(&self) -> &SharedTelemetryLayout {
        unsafe { &*(self.view.Value as *const SharedTelemetryLayout) }
    }

    fn layout_mut_ptr(&self) -> *mut SharedTelemetryLayout {
        self.view.Value as *mut SharedTelemetryLayout
    }

    /// Called by Settings UI to indicate it is visible and wants live audio peak metering.
    pub fn touch_ui_heartbeat(&self) {
        self.layout()
            .ui_heartbeat_ms
            .store(now_epoch_ms(), Ordering::Relaxed);
    }

    /// Returns true if Settings UI sent a heartbeat within the last 2.0 seconds.
    pub fn is_ui_meter_active(&self) -> bool {
        let last = self.layout().ui_heartbeat_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        now_epoch_ms().saturating_sub(last) <= 2_000
    }

    pub fn clear_ui_heartbeat(&self) {
        self.layout().ui_heartbeat_ms.store(0, Ordering::Relaxed);
    }

    pub fn update_audio_peaks(&self, sys_l: f32, sys_r: f32, mic_l: f32, mic_r: f32) {
        let l = self.layout();
        l.sys_peak_l_bits.store(sys_l.to_bits(), Ordering::Relaxed);
        l.sys_peak_r_bits.store(sys_r.to_bits(), Ordering::Relaxed);
        l.mic_peak_l_bits.store(mic_l.to_bits(), Ordering::Relaxed);
        l.mic_peak_r_bits.store(mic_r.to_bits(), Ordering::Relaxed);
    }

    pub fn read_audio_peaks(&self) -> AudioLevels {
        let l = self.layout();
        AudioLevels {
            sys_l: sanitize_unit_f32(f32::from_bits(l.sys_peak_l_bits.load(Ordering::Relaxed))),
            sys_r: sanitize_unit_f32(f32::from_bits(l.sys_peak_r_bits.load(Ordering::Relaxed))),
            mic_l: sanitize_unit_f32(f32::from_bits(l.mic_peak_l_bits.load(Ordering::Relaxed))),
            mic_r: sanitize_unit_f32(f32::from_bits(l.mic_peak_r_bits.load(Ordering::Relaxed))),
        }
    }

    pub fn write_snapshot(&self, snap: &TelemetrySnapshot) {
        let _guard = match self.write_lock.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let p = self.layout_mut_ptr();
        unsafe {
            (*p).running.store(snap.running as u32, Ordering::Relaxed);
            (*p).paused.store(snap.paused as u32, Ordering::Relaxed);
            (*p).live_rec.store(snap.live_rec as u32, Ordering::Relaxed);
            (*p).live_rec_sec.store(snap.live_rec_sec, Ordering::Relaxed);
            (*p).buffered_ms
                .store((snap.buffered_sec.max(0.0) * 1000.0) as u64, Ordering::Relaxed);
            (*p).ram_kb
                .store((snap.ram_mb.max(0.0) * 1024.0) as u64, Ordering::Relaxed);
            (*p).frames.store(snap.frames, Ordering::Relaxed);
            (*p).dropped.store(snap.dropped, Ordering::Relaxed);
            (*p).recovery_count
                .store(snap.recovery_count, Ordering::Relaxed);
            (*p).audio_switch_count
                .store(snap.audio_switch_count, Ordering::Relaxed);
            (*p).save_hotkey_ok
                .store(snap.save_hotkey_ok as u32, Ordering::Relaxed);
            (*p).quick_save_hotkey_ok
                .store(snap.quick_save_hotkey_ok as u32, Ordering::Relaxed);
            (*p).record_hotkey_ok
                .store(snap.record_hotkey_ok as u32, Ordering::Relaxed);
            (*p).bookmark_hotkey_ok
                .store(snap.bookmark_hotkey_ok as u32, Ordering::Relaxed);

            // Seqlock write for string fields (odd = writing, even = stable) with proper memory fences
            let s = (*p).seq.load(Ordering::Relaxed);
            let odd = s.wrapping_add(1) | 1;
            (*p).seq.store(odd, Ordering::Relaxed);
            fence(Ordering::Release);
            write_cstr_buf_raw(std::ptr::addr_of_mut!((*p).target) as *mut u8, STR_SMALL, &snap.target);
            write_cstr_buf_raw(std::ptr::addr_of_mut!((*p).message) as *mut u8, STR_SMALL, &snap.message);
            write_cstr_buf_raw(std::ptr::addr_of_mut!((*p).last_saved) as *mut u8, STR_PATH, &snap.last_saved);
            write_cstr_buf_raw(std::ptr::addr_of_mut!((*p).error) as *mut u8, STR_SMALL, &snap.error);
            write_cstr_buf_raw(std::ptr::addr_of_mut!((*p).last_recovery) as *mut u8, STR_SMALL, &snap.last_recovery);
            write_cstr_buf_raw(std::ptr::addr_of_mut!((*p).sys_audio_dev) as *mut u8, STR_SMALL, &snap.sys_audio_dev);
            write_cstr_buf_raw(std::ptr::addr_of_mut!((*p).mic_audio_dev) as *mut u8, STR_SMALL, &snap.mic_audio_dev);
            write_cstr_buf_raw(std::ptr::addr_of_mut!((*p).active_encoder) as *mut u8, STR_SMALL, &snap.active_encoder);
            write_cstr_buf_raw(std::ptr::addr_of_mut!((*p).active_backend) as *mut u8, STR_TINY, &snap.active_backend);
            write_cstr_buf_raw(std::ptr::addr_of_mut!((*p).active_codec) as *mut u8, STR_TINY, &snap.active_codec);
            fence(Ordering::Release);
            (*p).seq.store(odd.wrapping_add(1), Ordering::Release);
        }
    }

    pub fn read_snapshot(&self) -> TelemetrySnapshot {
        let p = self.view.Value as *const SharedTelemetryLayout;
        unsafe {
            if (*p).magic.load(Ordering::Acquire) != SHM_MAGIC
                || (*p).version.load(Ordering::Acquire) != SHM_VERSION
            {
                return TelemetrySnapshot::default();
            }
            let raw_buf_sec = (*p).buffered_ms.load(Ordering::Relaxed) as f64 / 1000.0;
            let raw_ram_mb = (*p).ram_kb.load(Ordering::Relaxed) as f64 / 1024.0;
            let mut snap = TelemetrySnapshot {
                running: (*p).running.load(Ordering::Relaxed) != 0,
                paused: (*p).paused.load(Ordering::Relaxed) != 0,
                live_rec: (*p).live_rec.load(Ordering::Relaxed) != 0,
                live_rec_sec: (*p).live_rec_sec.load(Ordering::Relaxed),
                buffered_sec: if raw_buf_sec.is_finite() {
                    raw_buf_sec.clamp(0.0, 86_400.0)
                } else {
                    0.0
                },
                ram_mb: if raw_ram_mb.is_finite() {
                    raw_ram_mb.clamp(0.0, 1_048_576.0)
                } else {
                    0.0
                },
                frames: (*p).frames.load(Ordering::Relaxed),
                dropped: (*p).dropped.load(Ordering::Relaxed),
                recovery_count: (*p).recovery_count.load(Ordering::Relaxed),
                audio_switch_count: (*p).audio_switch_count.load(Ordering::Relaxed),
                save_hotkey_ok: (*p).save_hotkey_ok.load(Ordering::Relaxed) != 0,
                quick_save_hotkey_ok: (*p).quick_save_hotkey_ok.load(Ordering::Relaxed) != 0,
                record_hotkey_ok: (*p).record_hotkey_ok.load(Ordering::Relaxed) != 0,
                bookmark_hotkey_ok: (*p).bookmark_hotkey_ok.load(Ordering::Relaxed) != 0,
                ..Default::default()
            };

            for _ in 0..4 {
                let s1 = (*p).seq.load(Ordering::Acquire);
                if s1 & 1 != 0 {
                    std::hint::spin_loop();
                    continue;
                }
                let target = read_cstr_buf_raw(std::ptr::addr_of!((*p).target) as *const u8, STR_SMALL);
                let message = read_cstr_buf_raw(std::ptr::addr_of!((*p).message) as *const u8, STR_SMALL);
                let last_saved = read_cstr_buf_raw(std::ptr::addr_of!((*p).last_saved) as *const u8, STR_PATH);
                let error = read_cstr_buf_raw(std::ptr::addr_of!((*p).error) as *const u8, STR_SMALL);
                let last_recovery = read_cstr_buf_raw(std::ptr::addr_of!((*p).last_recovery) as *const u8, STR_SMALL);
                let sys_audio_dev = read_cstr_buf_raw(std::ptr::addr_of!((*p).sys_audio_dev) as *const u8, STR_SMALL);
                let mic_audio_dev = read_cstr_buf_raw(std::ptr::addr_of!((*p).mic_audio_dev) as *const u8, STR_SMALL);
                let active_encoder = read_cstr_buf_raw(std::ptr::addr_of!((*p).active_encoder) as *const u8, STR_SMALL);
                let active_backend = read_cstr_buf_raw(std::ptr::addr_of!((*p).active_backend) as *const u8, STR_TINY);
                let active_codec = read_cstr_buf_raw(std::ptr::addr_of!((*p).active_codec) as *const u8, STR_TINY);
                fence(Ordering::Acquire);
                let s2 = (*p).seq.load(Ordering::Relaxed);
                if s1 == s2 {
                    snap.target = target;
                    snap.message = message;
                    snap.last_saved = last_saved;
                    snap.error = error;
                    snap.last_recovery = last_recovery;
                    snap.sys_audio_dev = sys_audio_dev;
                    snap.mic_audio_dev = mic_audio_dev;
                    snap.active_encoder = active_encoder;
                    snap.active_backend = active_backend;
                    snap.active_codec = active_codec;
                    break;
                }
            }
            snap
        }
    }
}

impl Drop for SharedTelemetry {
    fn drop(&mut self) {
        unsafe {
            if !self.view.Value.is_null() {
                let _ = UnmapViewOfFile(self.view);
            }
            if !self.handle.is_invalid() {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

unsafe fn write_cstr_buf_raw(dst: *mut u8, cap: usize, src: &str) {
    let bytes = src.as_bytes();
    let max_len = cap.saturating_sub(1);
    let mut len = bytes.len().min(max_len);
    while len > 0 && !src.is_char_boundary(len) {
        len -= 1;
    }
    for i in 0..len {
        std::ptr::write_volatile(dst.add(i), bytes[i]);
    }
    std::ptr::write_volatile(dst.add(len), 0);
}

unsafe fn read_cstr_buf_raw(src: *const u8, cap: usize) -> String {
    let mut local = Vec::with_capacity(cap.min(64));
    for i in 0..cap {
        let b = std::ptr::read_volatile(src.add(i));
        if b == 0 {
            break;
        }
        local.push(b);
    }
    String::from_utf8_lossy(&local).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_unit_f32_rejects_nan_and_inf() {
        assert_eq!(sanitize_unit_f32(f32::NAN), 0.0);
        assert_eq!(sanitize_unit_f32(f32::INFINITY), 0.0);
        assert_eq!(sanitize_unit_f32(f32::NEG_INFINITY), 0.0);
        assert_eq!(sanitize_unit_f32(-0.5), 0.0);
        assert_eq!(sanitize_unit_f32(1.5), 1.0);
        assert!((sanitize_unit_f32(0.42) - 0.42).abs() < 1e-6);
    }

    #[test]
    fn sddl_dacl_creates_and_roundtrips_telemetry() {
        let guard = unsafe { SddlSecurityGuard::current_user_dacl() };
        assert!(guard.is_some(), "Expected valid current-user SDDL security descriptor");

        let shm = SharedTelemetry::create_or_open().expect("create_or_open");
        shm.update_audio_peaks(f32::NAN, f32::INFINITY, 0.75, -1.0);
        let peaks = shm.read_audio_peaks();
        assert_eq!(peaks.sys_l, 0.0);
        assert_eq!(peaks.sys_r, 0.0);
        assert!((peaks.mic_l - 0.75).abs() < 1e-6);
        assert_eq!(peaks.mic_r, 0.0);
    }
}
