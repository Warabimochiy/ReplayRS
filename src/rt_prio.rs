//! Real-time Multimedia Class Scheduler Service (MMCSS) & GPU priority helpers.
//!
//! Native hardware recorders (AMD Adrenalin, NVIDIA ShadowPlay, OBS Studio) register capture,
//! video-encoder, and WASAPI audio threads with Windows MMCSS (`avrt.dll`) so 95-100% CPU/GPU
//! game workloads do not starve frame pacing or audio packet draining.

use crate::diag;
use std::ffi::c_void;
use std::sync::{Once, OnceLock};
use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetProcessInformation, ProcessPowerThrottling,
    SetProcessInformation, SetThreadPriority, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, THREAD_PRIORITY, THREAD_PRIORITY_ABOVE_NORMAL,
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

/// Result of opting out of Windows 10/11 EcoQoS (`ProcessPowerThrottling`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerThrottlingStatus {
    pub supported: bool,
    pub control_mask: u32,
    pub state_mask: u32,
}

static POWER_THROTTLE_ONCE: Once = Once::new();

/// Query current process `PROCESS_POWER_THROTTLING_STATE` (`(ControlMask, StateMask)`).
pub fn query_process_power_throttling() -> Option<(u32, u32)> {
    unsafe {
        let mut state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: 0,
            StateMask: 0,
        };
        if GetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &mut state as *mut _ as *mut c_void,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
        .is_ok()
        {
            Some((state.ControlMask, state.StateMask))
        } else {
            None
        }
    }
}

/// Opt out of Windows 11 EcoQoS E-core pinning & 15.6 ms timer-resolution throttling
/// (`PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION`,
/// `StateMask = 0`). Falls back cleanly to `EXECUTION_SPEED` only on Windows 10 1709–22H2, and
/// returns `supported: false` on pre-1709 builds without failing.
pub fn disable_process_power_throttling() -> PowerThrottlingStatus {
    unsafe {
        let both_masks = PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;
        for mask in [both_masks, PROCESS_POWER_THROTTLING_EXECUTION_SPEED] {
            let state = PROCESS_POWER_THROTTLING_STATE {
                Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: mask,
                StateMask: 0,
            };
            if SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                &state as *const _ as *const c_void,
                std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
            .is_ok()
            {
                let (ctrl, st) = query_process_power_throttling().unwrap_or((mask, 0));
                return PowerThrottlingStatus {
                    supported: true,
                    control_mask: ctrl,
                    state_mask: st,
                };
            }
        }
        PowerThrottlingStatus {
            supported: false,
            control_mask: 0,
            state_mask: 0,
        }
    }
}

/// Run `disable_process_power_throttling()` once per process and record the result in `diagnostic.log`.
pub fn ensure_process_power_throttling_disabled() {
    POWER_THROTTLE_ONCE.call_once(|| {
        let status = disable_process_power_throttling();
        if status.supported {
            diag::log_info(
                "rt_prio",
                &format!(
                    "EcoQoS opt-out active: ProcessPowerThrottling ControlMask=0x{:X} StateMask=0x{:X}",
                    status.control_mask, status.state_mask
                ),
            );
        } else {
            diag::log_info(
                "rt_prio",
                "ProcessPowerThrottling API unavailable on this Windows build (skipped)",
            );
        }
    });
}

/// Opt-in mild GPU command-queue priority elevation (`IDXGIDevice::SetGPUThreadPriority(+1)`).
///
/// Uses mild `+1` instead of aggressive `+5` to avoid degrading 3D game frame times.
/// Returns `true` if WDDM accepted the priority request (non-elevated `E_ACCESSDENIED` is safely ignored).
pub fn try_boost_gpu_thread_priority(device: &ID3D11Device) -> bool {
    unsafe {
        let Ok(dxgi_dev) = device.cast::<IDXGIDevice>() else {
            return false;
        };
        match dxgi_dev.SetGPUThreadPriority(1) {
            Ok(()) => {
                diag::log_info("rt_prio", "Opt-in GPU thread priority (+1) enabled");
                true
            }
            Err(e) => {
                diag::log_info(
                    "rt_prio",
                    &format!("Opt-in GPU thread priority (+1) unavailable/denied: {}", e),
                );
                false
            }
        }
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

    #[test]
    fn ecoqos_opt_out_sets_state_mask_zero() {
        let status = disable_process_power_throttling();
        if status.supported {
            assert_eq!(
                status.state_mask, 0,
                "Expected EcoQoS StateMask = 0 after opt-out, got 0x{:X}",
                status.state_mask
            );
            assert_ne!(
                status.control_mask & PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
                0
            );
        }
    }
}
