//! Real-time Multimedia Class Scheduler Service (MMCSS) & GPU priority helpers.
//!
//! Native hardware recorders (AMD Adrenalin, NVIDIA ShadowPlay, OBS Studio) register capture,
//! video-encoder, and WASAPI audio threads with Windows MMCSS (`avrt.dll`) so 95-100% CPU/GPU
//! game workloads do not starve frame pacing or audio packet draining.

use std::ffi::c_void;
use std::sync::OnceLock;
use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY, THREAD_PRIORITY_ABOVE_NORMAL,
    THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_NORMAL,
};

type FnAvSetMmThreadCharacteristicsW =
    unsafe extern "system" fn(PCWSTR, *mut u32) -> HANDLE;
type FnAvRevertMmThreadCharacteristics =
    unsafe extern "system" fn(HANDLE) -> i32;

struct AvrtApi {
    _module: usize,
    set_char: FnAvSetMmThreadCharacteristicsW,
    revert_char: FnAvRevertMmThreadCharacteristics,
}

static AVRT_API: OnceLock<Option<AvrtApi>> = OnceLock::new();

fn load_avrt() -> Option<&'static AvrtApi> {
    AVRT_API
        .get_or_init(|| unsafe {
            let dll: Vec<u16> = "avrt.dll\0".encode_utf16().collect();
            let Ok(hmod): Result<HMODULE, _> = LoadLibraryW(PCWSTR(dll.as_ptr())) else {
                return None;
            };
            let Some(p_set) = GetProcAddress(hmod, windows::core::s!("AvSetMmThreadCharacteristicsW")) else {
                let _ = FreeLibrary(hmod);
                return None;
            };
            let Some(p_rev) = GetProcAddress(hmod, windows::core::s!("AvRevertMmThreadCharacteristics")) else {
                let _ = FreeLibrary(hmod);
                return None;
            };
            Some(AvrtApi {
                _module: hmod.0 as usize,
                set_char: std::mem::transmute(p_set),
                revert_char: std::mem::transmute(p_rev),
            })
        })
        .as_ref()
}

/// Thread real-time scheduling profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtProfile {
    /// WASAPI capture & AAC encoding threads (highest latency sensitivity).
    ProAudio,
    /// DXGI/WGC capture & hardware video encoder threads.
    Capture,
}

/// RAII guard that registers the current thread with Windows MMCSS and elevates Win32 thread
/// priority, reverting cleanly when the thread exits.
pub struct RtThreadGuard {
    avrt_handle: Option<usize>,
    had_priority_boost: bool,
}

impl RtThreadGuard {
    pub fn enter(profile: RtProfile) -> Self {
        let (task_name, fallback_prio): (&str, THREAD_PRIORITY) = match profile {
            RtProfile::ProAudio => ("Pro Audio", THREAD_PRIORITY_HIGHEST),
            RtProfile::Capture => ("Capture", THREAD_PRIORITY_ABOVE_NORMAL),
        };

        let mut avrt_handle: Option<usize> = None;
        if let Some(api) = load_avrt() {
            let wide: Vec<u16> = task_name
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut task_idx: u32 = 0;
            let h = unsafe { (api.set_char)(PCWSTR(wide.as_ptr()), &mut task_idx) };
            if !h.is_invalid() && !h.0.is_null() {
                avrt_handle = Some(h.0 as usize);
            }
        }

        // Also ensure Win32 thread priority is elevated if MMCSS registration was unavailable
        // (or as an extra guarantee for audio threads).
        let had_priority_boost = if avrt_handle.is_none() {
            unsafe { SetThreadPriority(GetCurrentThread(), fallback_prio).is_ok() }
        } else {
            false
        };

        Self {
            avrt_handle,
            had_priority_boost,
        }
    }

    #[cfg(test)]
    pub fn is_mmcss_active(&self) -> bool {
        self.avrt_handle.is_some()
    }
}

impl Drop for RtThreadGuard {
    fn drop(&mut self) {
        if let Some(raw) = self.avrt_handle.take() {
            if let Some(api) = load_avrt() {
                unsafe {
                    let _ = (api.revert_char)(HANDLE(raw as *mut c_void));
                }
            }
        }
        if self.had_priority_boost {
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);
            }
        }
    }
}

/// Best-effort GPU command-queue priority elevation (`IDXGIDevice::SetGPUThreadPriority`).
///
/// Helps D3D11 `VideoProcessorBlt` complete promptly when a 3D game saturates 99% GPU utilization.
/// Returns `true` if a positive GPU priority was accepted by WDDM (elevated privileges may be
/// required on some Windows builds; non-elevated `E_ACCESSDENIED` is safely ignored).
pub fn try_boost_gpu_thread_priority(device: &ID3D11Device) -> bool {
    unsafe {
        let Ok(dxgi_dev) = device.cast::<IDXGIDevice>() else {
            return false;
        };
        // Priority range is -7..=7; try high (+5), then mild (+1).
        for prio in [5i32, 1i32] {
            if dxgi_dev.SetGPUThreadPriority(prio).is_ok() {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mmcss_pro_audio_and_capture_guards_enter_and_drop_cleanly() {
        let g1 = RtThreadGuard::enter(RtProfile::ProAudio);
        let active1 = g1.is_mmcss_active();
        drop(g1);

        let g2 = RtThreadGuard::enter(RtProfile::Capture);
        let active2 = g2.is_mmcss_active();
        drop(g2);

        // On standard Windows desktop editions avrt.dll is always present and succeeds.
        assert!(active1, "MMCSS Pro Audio registration should succeed on Windows");
        assert!(active2, "MMCSS Capture registration should succeed on Windows");
    }
}
