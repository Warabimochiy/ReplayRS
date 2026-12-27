use crate::config::{AppConfig, AudioTrackMode, ProcessLoopbackMode};
use crate::diag;
use crate::ring_buffer::ReplayRingBuffer;
use crate::telemetry::SharedTelemetry;
use replayrs_core::{MicDspChain, MicDspConfig, SpscAudioRing};
#[cfg(test)]
use replayrs_core::SPSC_CAP;
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::{implement, Interface, GUID, HRESULT, PCWSTR, PROPVARIANT};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, ActivateAudioInterfaceAsync, EDataFlow, ERole,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    DEVICE_STATE, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFTransform, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Audio, MFAudioFormat_AAC, MFAudioFormat_PCM, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IAgileObject,
    IAgileObject_Impl, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateWaitableTimerExW, SetEvent, SetWaitableTimer, WaitForMultipleObjects,
    WaitForSingleObject, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

// CLSID_AACMFTEncoder: {93AF0C51-2275-45d2-A35B-F2BA21CAED00}
const CLSID_AAC_MFT_ENCODER: GUID = GUID::from_u128(0x93af0c51_2275_45d2_a35b_f2ba21caed00);
// KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: {00000003-0000-0010-8000-00aa00389b71}
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
/// Exact 2x AAC-LC frame size (2048 stereo frames = 42.667ms @ 48kHz -> 23.44Hz wakeups,
/// halving timer/COM/mutex overhead vs 20ms chunks while staying aligned with AAC 1024-frame blocks!)
const CHUNK_FRAMES: usize = 2048;
const CHUNK_SAMPLES: usize = CHUNK_FRAMES * (AUDIO_CHANNELS as usize);

/// Reusable scratch buffer holding encoded AAC packets from one tick so `AacEncoder` performs
/// zero per-packet heap allocations before copying into `ReplayRingBuffer`'s `SlabPool`.
#[derive(Default)]
struct AacPacketScratch {
    bytes: Vec<u8>,
    entries: Vec<(usize, usize, i64, i64)>,
}

impl AacPacketScratch {
    fn clear(&mut self) {
        self.bytes.clear();
        self.entries.clear();
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn push(&mut self, data: &[u8], pts_100ns: i64, duration_100ns: i64) {
        let start = self.bytes.len();
        self.bytes.extend_from_slice(data);
        self.entries.push((start, self.bytes.len(), pts_100ns, duration_100ns));
    }

    fn iter(&self) -> impl Iterator<Item = (&[u8], i64, i64)> {
        self.entries
            .iter()
            .map(|&(s, e, pts, dur)| (&self.bytes[s..e], pts, dur))
    }
}

/// Shared audio runtime state exposed to Engine / Telemetry / UI
pub struct AudioSharedState {
    pub sys_device_name: Mutex<String>,
    pub mic_device_name: Mutex<String>,
    pub switch_count: AtomicU32,
    pub discontinuity_count_sys: AtomicU32,
    pub discontinuity_count_mic: AtomicU32,
    pub reopen_sys: AtomicBool,
    pub reopen_mic: AtomicBool,
    pub wake_sys_handle: Mutex<usize>,
    pub wake_mic_handle: Mutex<usize>,
}

impl Default for AudioSharedState {
    fn default() -> Self {
        Self {
            sys_device_name: Mutex::new(String::new()),
            mic_device_name: Mutex::new(String::new()),
            switch_count: AtomicU32::new(0),
            discontinuity_count_sys: AtomicU32::new(0),
            discontinuity_count_mic: AtomicU32::new(0),
            reopen_sys: AtomicBool::new(false),
            reopen_mic: AtomicBool::new(false),
            wake_sys_handle: Mutex::new(0),
            wake_mic_handle: Mutex::new(0),
        }
    }
}

impl AudioSharedState {
    pub fn request_redetect(&self) {
        self.reopen_sys.store(true, Ordering::SeqCst);
        self.reopen_mic.store(true, Ordering::SeqCst);
        self.signal_wake_handles();
    }

    pub fn signal_wake_for(&self, is_loopback: bool) {
        unsafe {
            let lock = if is_loopback {
                &self.wake_sys_handle
            } else {
                &self.wake_mic_handle
            };
            if let Ok(h) = lock.lock() {
                if *h != 0 {
                    let _ = SetEvent(HANDLE(*h as *mut _));
                }
            }
        }
    }

    pub fn signal_wake_handles(&self) {
        self.signal_wake_for(true);
        self.signal_wake_for(false);
    }
}

#[implement(IMMNotificationClient)]
struct EndpointChangeNotifier {
    is_loopback: bool,
    target_flow: EDataFlow,
    follow_default: bool,
    watched_device_id: String,
    opened_device_id: Arc<Mutex<String>>,
    reopen_flag: Arc<AtomicBool>,
    switch_counter: Arc<AudioSharedState>,
}

impl EndpointChangeNotifier {
    fn affects_active_endpoint(&self, dev_id: &str) -> bool {
        if !self.watched_device_id.is_empty() {
            return dev_id.eq_ignore_ascii_case(&self.watched_device_id);
        }
        if let Ok(cur) = self.opened_device_id.lock() {
            cur.is_empty() || dev_id.eq_ignore_ascii_case(&cur)
        } else {
            false
        }
    }

    fn signal_reopen(&self) {
        self.reopen_flag.store(true, Ordering::SeqCst);
        self.switch_counter.signal_wake_for(self.is_loopback);
    }
}

impl IMMNotificationClient_Impl for EndpointChangeNotifier_Impl {
    fn OnDeviceStateChanged(
        &self,
        pwstrdeviceid: &PCWSTR,
        _dwnewstate: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let dev_id = unsafe { pwstrdeviceid.to_string().unwrap_or_default() };
            if self.affects_active_endpoint(&dev_id) {
                self.signal_reopen();
            }
        }));
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let dev_id = unsafe { pwstrdeviceid.to_string().unwrap_or_default() };
            if self.affects_active_endpoint(&dev_id) {
                self.signal_reopen();
            }
        }));
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if self.follow_default && flow == self.target_flow && role == eConsole {
                let new_id = unsafe { pwstrdefaultdeviceid.to_string().unwrap_or_default() };
                let actually_changed = self
                    .opened_device_id
                    .lock()
                    .map(|cur| cur.is_empty() || !cur.eq_ignore_ascii_case(&new_id))
                    .unwrap_or(true);
                if actually_changed {
                    self.switch_counter.switch_count.fetch_add(1, Ordering::Relaxed);
                    self.signal_reopen();
                }
            }
        }));
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
struct NativeAudioFormat {
    sample_rate: u32,
    channels: u16,
    bits_per_sample: u16,
    is_float: bool,
    channel_mask: u32,
    passthrough_48k_s16_stereo: bool,
}

/// Stateful phase-continuous linear resampler for native WASAPI fallback streams.
/// Eliminates both packet-boundary click artifacts and long-term sample-rate rounding drift
/// (e.g. 44.1kHz USB DAC 448-frame packets -> 48kHz stays <1 frame error over hours).
#[derive(Debug, Clone, Copy, Default)]
struct NativeResamplerState {
    /// Fractional position inside the current packet (range: -1.0..in_frames; negative interpolates from prev_frame).
    phase: f64,
    prev_l: f32,
    prev_r: f32,
    has_prev: bool,
}

impl NativeResamplerState {
    fn reset(&mut self) {
        self.phase = 0.0;
        self.prev_l = 0.0;
        self.prev_r = 0.0;
        self.has_prev = false;
    }

    fn advance_silent(&mut self, in_frames: usize, fmt: NativeAudioFormat) -> usize {
        if in_frames == 0 {
            return 0;
        }
        self.prev_l = 0.0;
        self.prev_r = 0.0;
        self.has_prev = true;
        if fmt.sample_rate == AUDIO_SAMPLE_RATE {
            self.phase = 0.0;
            return in_frames;
        }
        let step = fmt.sample_rate as f64 / AUDIO_SAMPLE_RATE as f64;
        let limit = (in_frames as f64) - 1e-9;
        let mut count = 0usize;
        while self.phase < limit {
            count += 1;
            self.phase += step;
        }
        self.phase -= in_frames as f64;
        count
    }
}

pub struct AudioPipeline {
    stop_flag: Arc<AtomicBool>,
    shared: Arc<AudioSharedState>,
    handles: Vec<JoinHandle<()>>,
}

impl AudioPipeline {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        cfg: &AppConfig,
        epoch: Instant,
        paused_flag: Arc<AtomicBool>,
        paused_accum_ns: Arc<AtomicU64>,
        resume_gen: Arc<AtomicU32>,
        ring: Arc<Mutex<ReplayRingBuffer>>,
        last_error: Arc<Mutex<Option<String>>>,
        shared: Arc<AudioSharedState>,
        telemetry: Option<Arc<SharedTelemetry>>,
    ) -> Result<Self, String> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::new();

        if !cfg.capture_system_audio && !cfg.capture_mic_audio {
            if let Ok(mut n) = shared.sys_device_name.lock() {
                n.clear();
            }
            if let Ok(mut n) = shared.mic_device_name.lock() {
                n.clear();
            }
            return Ok(Self {
                stop_flag,
                shared,
                handles,
            });
        }

        let sys_buf = Arc::new(SpscAudioRing::new());
        let mic_buf = Arc::new(SpscAudioRing::new());

        if cfg.capture_system_audio {
            let stop_c = stop_flag.clone();
            let paused_c = paused_flag.clone();
            let buf_c = sys_buf.clone();
            let dev_id = cfg.system_audio_device_id.clone();
            let pl_mode = cfg.process_loopback_mode;
            let pl_target = cfg.process_loopback_target_exe.clone();
            let shared_c = shared.clone();
            handles.push(
                thread::Builder::new()
                    .name("wasapi_loopback".to_string())
                    .spawn(move || {
                        run_wasapi_capture(
                            true, &dev_id, pl_mode, &pl_target, buf_c, paused_c, stop_c, shared_c,
                        );
                    })
                    .map_err(|e| format!("spawn loopback: {}", e))?,
            );
        }

        if cfg.capture_mic_audio {
            let stop_c = stop_flag.clone();
            let paused_c = paused_flag.clone();
            let buf_c = mic_buf.clone();
            let dev_id = cfg.mic_audio_device_id.clone();
            let shared_c = shared.clone();
            handles.push(
                thread::Builder::new()
                    .name("wasapi_mic".to_string())
                    .spawn(move || {
                        run_wasapi_capture(
                            false,
                            &dev_id,
                            ProcessLoopbackMode::Disabled,
                            "",
                            buf_c,
                            paused_c,
                            stop_c,
                            shared_c,
                        );
                    })
                    .map_err(|e| format!("spawn mic: {}", e))?,
            );
        }

        let stop_enc = stop_flag.clone();
        let cap_sys = cfg.capture_system_audio;
        let cap_mic = cfg.capture_mic_audio;
        let sys_vol = cfg.system_audio_volume;
        let mic_vol = cfg.mic_audio_volume;
        let mic_dsp_enabled = cfg.mic_dsp_enabled;
        let mic_rnnoise_enabled = cfg.mic_rnnoise_enabled;
        let mic_gate_threshold_db = cfg.mic_gate_threshold_db;
        let track_mode = cfg.audio_track_mode;
        let bitrate_bps = cfg.audio_bitrate_kbps * 1000;

        let (aac_ready_tx, aac_ready_rx) = std::sync::mpsc::channel::<()>();

        handles.push(
            thread::Builder::new()
                .name("aac_audio_enc".to_string())
                .spawn(move || {
                    run_audio_clock_and_encode(
                        epoch,
                        paused_accum_ns,
                        resume_gen,
                        cap_sys,
                        cap_mic,
                        sys_vol,
                        mic_vol,
                        mic_dsp_enabled,
                        mic_rnnoise_enabled,
                        mic_gate_threshold_db,
                        track_mode,
                        bitrate_bps,
                        sys_buf,
                        mic_buf,
                        ring,
                        last_error,
                        telemetry,
                        paused_flag,
                        stop_enc,
                        aac_ready_tx,
                    );
                })
                .map_err(|e| format!("spawn audio enc: {}", e))?,
        );

        // Wait briefly for AacEncoder::new to publish `audio_user_data` so immediate live recording never drops audio
        let _ = aac_ready_rx.recv_timeout(Duration::from_millis(1500));

        Ok(Self {
            stop_flag,
            shared,
            handles,
        })
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.shared.signal_wake_handles();
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

unsafe fn parse_waveformat(ptr: *const WAVEFORMATEX) -> NativeAudioFormat {
    let wf = &*ptr;
    let mut channel_mask = 0u32;
    let is_float = if wf.wFormatTag as u32 == WAVE_FORMAT_IEEE_FLOAT {
        true
    } else if wf.wFormatTag as u32 == WAVE_FORMAT_EXTENSIBLE && wf.cbSize >= 22 {
        let ext = &*(ptr as *const WAVEFORMATEXTENSIBLE);
        channel_mask = std::ptr::addr_of!(ext.dwChannelMask).read_unaligned();
        let sub = std::ptr::addr_of!(ext.SubFormat).read_unaligned();
        sub == SUBTYPE_IEEE_FLOAT
    } else {
        false
    };
    let channels = wf.nChannels.max(1);
    let sample_rate = wf.nSamplesPerSec.max(8_000);
    let bits_per_sample = wf.wBitsPerSample.max(8);
    let passthrough_48k_s16_stereo =
        !is_float && bits_per_sample == 16 && channels == AUDIO_CHANNELS && sample_rate == AUDIO_SAMPLE_RATE;
    NativeAudioFormat {
        sample_rate,
        channels,
        bits_per_sample,
        is_float,
        channel_mask,
        passthrough_48k_s16_stereo,
    }
}

/// Returns `(api_supported, official_24h2_fix)` for Windows WASAPI Process Loopback.
/// - `api_supported`: Windows 10 Build 20348+ (Server 2022 / Win11 21H2+).
/// - `official_24h2_fix`: Windows 11 24H2+ (Build 26100+), where Microsoft fixed the legacy
///   kernel crackling bug (OBS #8064). On builds `20348..26100`, ReplayRS warns the user and
///   proactively recreates the session during silence or discontinuity spikes.
pub fn process_loopback_supported_build() -> (bool, bool) {
    let build = crate::compat::query_os_version().build;
    (build >= 20348, build >= 26100)
}

/// Choose the root process PID whose subtree contains the most matching executable instances.
/// Prevents selecting a stray singleton crashpad/updater helper over the real Chromium/Electron
/// browser/Discord root process that spawns the audio utility subprocess.
fn select_root_process_pid(matches: &[(u32, u32)]) -> Option<u32> {
    if matches.is_empty() {
        return None;
    }
    let mut best_root: Option<(u32, usize)> = None;
    for &(pid, ppid) in matches {
        let is_root = !matches.iter().any(|&(other_pid, _)| other_pid == ppid);
        if !is_root {
            continue;
        }
        // Count how many matched processes descend from `pid` (with bounded hops against PID reuse cycles)
        let mut descendants = 0usize;
        for &(cand_pid, mut cur_ppid) in matches {
            if cand_pid == pid {
                continue;
            }
            for _ in 0..16 {
                if cur_ppid == pid {
                    descendants += 1;
                    break;
                }
                match matches.iter().find(|&&(p, _)| p == cur_ppid) {
                    Some(&(_, next_ppid)) if next_ppid != cur_ppid => cur_ppid = next_ppid,
                    _ => break,
                }
            }
        }
        if best_root.map(|(_, d)| descendants > d).unwrap_or(true) {
            best_root = Some((pid, descendants));
        }
    }
    best_root.map(|(pid, _)| pid).or_else(|| Some(matches[0].0))
}

/// Decide whether the 1 Hz Process Loopback supervisor should break and reopen the WASAPI stream.
/// Prevents an infinite 1 Hz reconnect storm when activation/Initialize() failed for `failed_pl_pid`
/// and ReplayRS intentionally fell back to standard system loopback (`active_pl_pid == None`).
#[inline]
fn should_switch_process_loopback(
    cur_pid: Option<u32>,
    active_pl_pid: Option<u32>,
    failed_pl_pid: Option<u32>,
) -> bool {
    if cur_pid == active_pl_pid {
        return false;
    }
    if active_pl_pid.is_none() && cur_pid.is_some() && cur_pid == failed_pl_pid {
        return false;
    }
    true
}

/// Handle-less, anti-cheat-safe root process-tree PID lookup by executable stem using
/// `CreateToolhelp32Snapshot` (zero `OpenProcess` calls). Skips ReplayRS's own PID.
/// For multi-process Electron/Chromium apps (e.g. `Discord.exe`, `Spotify.exe`), prefers the
/// root process with the largest matching descendant tree so Windows
/// `INCLUDE_TARGET_PROCESS_TREE` / `EXCLUDE_TARGET_PROCESS_TREE` covers the entire app tree!
pub fn find_process_pid_by_exe_stem(target_exe: &str) -> Option<u32> {
    let want = target_exe
        .trim()
        .trim_end_matches(".exe")
        .trim_end_matches(".EXE");
    if want.is_empty() {
        return None;
    }
    let self_pid = std::process::id();
    let mut matches: Vec<(u32, u32)> = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                if entry.th32ProcessID != 0 && entry.th32ProcessID != self_pid {
                    let end = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                    let stem = name
                        .trim()
                        .trim_end_matches(".exe")
                        .trim_end_matches(".EXE");
                    if stem.eq_ignore_ascii_case(want) {
                        matches.push((entry.th32ProcessID, entry.th32ParentProcessID));
                    }
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    select_root_process_pid(&matches)
}

/// Ref-counted Win32 event wrapper guaranteeing `CloseHandle` only runs after BOTH the caller
/// and any async COM callback (`ProcessLoopbackHandler`) have finished touching it.
struct OwnedEventHandle(usize);

impl OwnedEventHandle {
    fn as_handle(&self) -> HANDLE {
        HANDLE(self.0 as *mut _)
    }
}

impl Drop for OwnedEventHandle {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.0 as *mut _));
            }
        }
    }
}

#[repr(C)]
struct RawPropVariantBlob {
    vt: u16,
    w_reserved1: u16,
    w_reserved2: u16,
    w_reserved3: u16,
    blob: BLOB,
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ProcessLoopbackHandler {
    done_event: Arc<OwnedEventHandle>,
    result: Arc<Mutex<Option<Result<IAudioClient, String>>>>,
}

impl IAgileObject_Impl for ProcessLoopbackHandler_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for ProcessLoopbackHandler_Impl {
    fn ActivateCompleted(
        &self,
        activateoperation: Option<&IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let outcome = match activateoperation {
                Some(op) => unsafe {
                    let mut hr = HRESULT(0);
                    let mut unk: Option<windows::core::IUnknown> = None;
                    match op.GetActivateResult(&mut hr, &mut unk) {
                        Ok(()) => {
                            if hr.is_err() {
                                Err(format!("Process loopback activate HR=0x{:08X}", hr.0 as u32))
                            } else if let Some(u) = unk {
                                u.cast::<IAudioClient>()
                                    .map_err(|e| format!("Cast IAudioClient: {}", e))
                            } else {
                                Err("Process loopback returned null interface".to_string())
                            }
                        }
                        Err(e) => Err(format!("GetActivateResult: {}", e)),
                    }
                },
                None => Err("Null activation operation".to_string()),
            };
            if let Ok(mut g) = self.result.lock() {
                *g = Some(outcome);
            }
            unsafe {
                let _ = SetEvent(self.done_event.as_handle());
            }
        }));
        Ok(())
    }
}

/// Activate a handle-less PID-only WASAPI Process Loopback `IAudioClient` via
/// `ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK)`.
pub(crate) unsafe fn activate_process_loopback_client(
    target_pid: u32,
    mode: ProcessLoopbackMode,
) -> Result<IAudioClient, String> {
    let lb_mode = match mode {
        ProcessLoopbackMode::IncludeProcess => PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
        ProcessLoopbackMode::ExcludeProcess => PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
        ProcessLoopbackMode::Disabled => return Err("Process loopback disabled".to_string()),
    };

    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: target_pid,
                ProcessLoopbackMode: lb_mode,
            },
        },
    };

    // Wrap PROPVARIANT in ManuallyDrop so PropVariantClear NEVER calls CoTaskMemFree on stack `params`!
    assert!(
        std::mem::size_of::<RawPropVariantBlob>() <= std::mem::size_of::<PROPVARIANT>(),
        "RawPropVariantBlob layout check"
    );
    let mut pv = ManuallyDrop::new(PROPVARIANT::new());
    let raw_ptr = (&mut *pv as *mut PROPVARIANT) as *mut RawPropVariantBlob;
    std::ptr::write(
        raw_ptr,
        RawPropVariantBlob {
            vt: VT_BLOB.0,
            w_reserved1: 0,
            w_reserved2: 0,
            w_reserved3: 0,
            blob: BLOB {
                cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                pBlobData: (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS) as *mut u8,
            },
        },
    );

    let done_ev_raw = CreateEventW(None, true, false, PCWSTR::null())
        .map_err(|e| format!("CreateEventW: {}", e))?;
    let done_ev = Arc::new(OwnedEventHandle(done_ev_raw.0 as usize));
    let res_slot: Arc<Mutex<Option<Result<IAudioClient, String>>>> = Arc::new(Mutex::new(None));
    let handler: IActivateAudioInterfaceCompletionHandler = ProcessLoopbackHandler {
        done_event: done_ev.clone(),
        result: res_slot.clone(),
    }
    .into();

    let _op = ActivateAudioInterfaceAsync(
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        &IAudioClient::IID,
        Some(&*pv as *const PROPVARIANT),
        &handler,
    )
    .map_err(|e| format!("ActivateAudioInterfaceAsync: {}", e))?;

    let wait = WaitForSingleObject(done_ev.as_handle(), 3000);
    if wait != WAIT_OBJECT_0 {
        return Err("ActivateAudioInterfaceAsync timed out".to_string());
    }
    let out = res_slot
        .lock()
        .ok()
        .and_then(|mut g| g.take())
        .unwrap_or_else(|| Err("No activation result".to_string()));
    out
}

#[allow(clippy::too_many_arguments)]
fn run_wasapi_capture(
    is_loopback: bool,
    device_id: &str,
    process_loopback_mode: ProcessLoopbackMode,
    process_loopback_target_exe: &str,
    queue: Arc<SpscAudioRing>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    shared: Arc<AudioSharedState>,
) {
    let _rt_guard = crate::rt_prio::RtThreadGuard::enter(crate::rt_prio::RtProfile::ProAudio);
    let tag = if is_loopback { "audio_sys" } else { "audio_mic" };
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();

        let Ok(wake_event) = CreateEventW(None, false, false, PCWSTR::null()) else {
            if com_ok {
                CoUninitialize();
            }
            return;
        };
        if is_loopback {
            if let Ok(mut h) = shared.wake_sys_handle.lock() {
                *h = wake_event.0 as usize;
            }
        } else if let Ok(mut h) = shared.wake_mic_handle.lock() {
            *h = wake_event.0 as usize;
        }

        let reopen_local = Arc::new(AtomicBool::new(false));
        let opened_device_id = Arc::new(Mutex::new(String::new()));
        let enumerator: Option<IMMDeviceEnumerator> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok();
        let target_flow = if is_loopback { eRender } else { eCapture };

        let notifier_iface: Option<IMMNotificationClient> = enumerator.as_ref().and_then(|en| {
            let client: IMMNotificationClient = EndpointChangeNotifier {
                is_loopback,
                target_flow,
                follow_default: device_id.is_empty(),
                watched_device_id: device_id.to_string(),
                opened_device_id: opened_device_id.clone(),
                reopen_flag: reopen_local.clone(),
                switch_counter: shared.clone(),
            }
            .into();
            if en.RegisterEndpointNotificationCallback(&client).is_ok() {
                Some(client)
            } else {
                None
            }
        });

        let cap_event = CreateEventW(None, false, false, PCWSTR::null()).ok();
        let mut resample_scratch: Vec<i16> = Vec::with_capacity(4096);
        let mut resampler_state = NativeResamplerState::default();
        let (pl_supported, pl_official_24h2) = process_loopback_supported_build();
        let pl_wanted = is_loopback
            && process_loopback_mode != ProcessLoopbackMode::Disabled
            && !process_loopback_target_exe.trim().is_empty();
        if pl_wanted && !pl_supported {
            diag::log_warn(
                tag,
                "Process Loopback requires Windows 10 20348+ / Windows 11; falling back to system loopback",
            );
        } else if pl_wanted && !pl_official_24h2 {
            diag::log_warn(
                tag,
                "Process Loopback active on pre-24H2 Windows build (<26100): OBS #8064 crackling guard enabled",
            );
        }

        let mut failed_pl_pid: Option<u32> = None;

        while !stop.load(Ordering::Relaxed) {
            resampler_state.reset();
            reopen_local.store(false, Ordering::SeqCst);
            if is_loopback {
                if shared.reopen_sys.swap(false, Ordering::SeqCst) {
                    failed_pl_pid = None;
                }
            } else {
                shared.reopen_mic.store(false, Ordering::SeqCst);
            }

            let wfx = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: AUDIO_CHANNELS,
                nSamplesPerSec: AUDIO_SAMPLE_RATE,
                nAvgBytesPerSec: AUDIO_SAMPLE_RATE * (AUDIO_CHANNELS as u32) * 2,
                nBlockAlign: AUDIO_CHANNELS * 2,
                wBitsPerSample: 16,
                cbSize: 0,
            };

            let mut use_event_mode = false;
            let mut client_opt: Option<IAudioClient> = None;
            let mut active_fmt = NativeAudioFormat {
                sample_rate: AUDIO_SAMPLE_RATE,
                channels: AUDIO_CHANNELS,
                bits_per_sample: 16,
                is_float: false,
                channel_mask: 0,
                passthrough_48k_s16_stereo: true,
            };
            let mut actual_dev_id = String::new();
            let mut friendly_name = String::new();
            let mut active_pl_pid: Option<u32> = None;

            // 0. Optional Handle-less Process Loopback (Include / Exclude Target Process Tree)
            if pl_wanted && pl_supported {
                if let Some(pid) = find_process_pid_by_exe_stem(process_loopback_target_exe) {
                    if failed_pl_pid != Some(pid) {
                        match activate_process_loopback_client(pid, process_loopback_mode) {
                            Ok(pl_client) => {
                                let mode_lbl = match process_loopback_mode {
                                    ProcessLoopbackMode::IncludeProcess => "Only",
                                    ProcessLoopbackMode::ExcludeProcess => "Excl",
                                    ProcessLoopbackMode::Disabled => "",
                                };
                                let mut pl_inited = false;
                                if let Some(ev) = cap_event {
                                    let ev_flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                                        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
                                    if pl_client
                                        .Initialize(
                                            AUDCLNT_SHAREMODE_SHARED,
                                            ev_flags,
                                            200_000,
                                            0,
                                            &wfx,
                                            None,
                                        )
                                        .is_ok()
                                        && pl_client.SetEventHandle(ev).is_ok()
                                    {
                                        use_event_mode = true;
                                        client_opt = Some(pl_client);
                                        pl_inited = true;
                                    }
                                }
                                if !pl_inited {
                                    if let Ok(pl_poll) =
                                        activate_process_loopback_client(pid, process_loopback_mode)
                                    {
                                        if pl_poll
                                            .Initialize(
                                                AUDCLNT_SHAREMODE_SHARED,
                                                AUDCLNT_STREAMFLAGS_LOOPBACK,
                                                200_000,
                                                0,
                                                &wfx,
                                                None,
                                            )
                                            .is_ok()
                                        {
                                            client_opt = Some(pl_poll);
                                            pl_inited = true;
                                        }
                                    }
                                }
                                if pl_inited {
                                    failed_pl_pid = None;
                                    active_pl_pid = Some(pid);
                                    actual_dev_id = format!("process-loopback:{}", pid);
                                    friendly_name = format!(
                                        "Process Loopback ({}: {} [PID {}])",
                                        mode_lbl,
                                        process_loopback_target_exe.trim(),
                                        pid
                                    );
                                } else {
                                    failed_pl_pid = Some(pid);
                                    diag::log_warn(
                                        tag,
                                        &format!(
                                            "Process Loopback Initialize() failed for PID {}; auto-falling back to system loopback",
                                            pid
                                        ),
                                    );
                                }
                            }
                            Err(err) => {
                                failed_pl_pid = Some(pid);
                                diag::log_warn(
                                    tag,
                                    &format!(
                                        "Process Loopback activation failed for PID {} ({}); auto-falling back to system loopback",
                                        pid, err
                                    ),
                                );
                            }
                        }
                    }
                } else {
                    failed_pl_pid = None;
                    if process_loopback_mode == ProcessLoopbackMode::IncludeProcess {
                        // Target app not running yet in Include mode: leave SPSC ring cleanly silent
                        // (zero drift, zero CPU wakeups; AudioPopState primes cleanly on launch) and
                        // wake every 500ms or immediately on stop/reopen.
                        set_device_name(
                            &shared,
                            true,
                            format!(
                                "Process Loopback (Waiting: {})",
                                process_loopback_target_exe.trim()
                            ),
                        );
                        let _ = WaitForSingleObject(wake_event, 500);
                        continue;
                    }
                }
            }

            if client_opt.is_none() {
                let Ok((device, dev_id_open, dev_name_open)) =
                    open_mm_device(enumerator.as_ref(), is_loopback, device_id)
                else {
                    if let Ok(mut cur) = opened_device_id.lock() {
                        cur.clear();
                    }
                    set_device_name(&shared, is_loopback, String::new());
                    let _ = WaitForSingleObject(wake_event, 500);
                    continue;
                };
                actual_dev_id = dev_id_open;
                friendly_name = dev_name_open;

                let loopback_flag = if is_loopback {
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                } else {
                    0
                };
                let autoconv_flags = loopback_flag
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

                // 1. Preferred: Event-driven WASAPI with OS AUTOCONVERTPCM -> 48kHz stereo 16-bit PCM
                if let Some(ev) = cap_event {
                    if let Ok(ev_client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                        let ev_flags = autoconv_flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
                        if ev_client
                            .Initialize(AUDCLNT_SHAREMODE_SHARED, ev_flags, 1_000_000, 0, &wfx, None)
                            .is_ok()
                            && ev_client.SetEventHandle(ev).is_ok()
                        {
                            use_event_mode = true;
                            client_opt = Some(ev_client);
                        }
                    }
                }

                // 2. Polling WASAPI with AUTOCONVERTPCM
                if client_opt.is_none() {
                    if let Ok(poll_client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                        if poll_client
                            .Initialize(AUDCLNT_SHAREMODE_SHARED, autoconv_flags, 1_000_000, 0, &wfx, None)
                            .is_ok()
                        {
                            client_opt = Some(poll_client);
                        }
                    }
                }

                // 3. Universal Compatibility Fallback: Native GetMixFormat() + Rust downmix/resample
                //    (handles Bluetooth HFP 16kHz mono, pro USB DACs, surround endpoints rejecting AUTOCONVERTPCM)
                if client_opt.is_none() {
                    if let Ok(probe_client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                        if let Ok(mix_ptr) = probe_client.GetMixFormat() {
                            if !mix_ptr.is_null() {
                                let parsed = parse_waveformat(mix_ptr);
                                let mut init_ok = false;
                                if let Some(ev) = cap_event {
                                    if probe_client
                                        .Initialize(
                                            AUDCLNT_SHAREMODE_SHARED,
                                            loopback_flag | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                                            1_000_000,
                                            0,
                                            mix_ptr,
                                            None,
                                        )
                                        .is_ok()
                                        && probe_client.SetEventHandle(ev).is_ok()
                                    {
                                        use_event_mode = true;
                                        active_fmt = parsed;
                                        client_opt = Some(probe_client);
                                        init_ok = true;
                                    }
                                }
                                if !init_ok {
                                    if let Ok(fb_client) = device.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                                        if fb_client
                                            .Initialize(
                                                AUDCLNT_SHAREMODE_SHARED,
                                                loopback_flag,
                                                1_000_000,
                                                0,
                                                mix_ptr,
                                                None,
                                            )
                                            .is_ok()
                                        {
                                            active_fmt = parsed;
                                            client_opt = Some(fb_client);
                                        }
                                    }
                                }
                                CoTaskMemFree(Some(mix_ptr as *const _));
                            }
                        }
                    }
                }
            }

            let Some(client) = client_opt else {
                let _ = WaitForSingleObject(wake_event, 500);
                continue;
            };

            let Ok(cap_client) = client.GetService::<IAudioCaptureClient>() else {
                let _ = WaitForSingleObject(wake_event, 500);
                continue;
            };

            if client.Start().is_err() {
                let _ = WaitForSingleObject(wake_event, 500);
                continue;
            }

            if let Ok(mut cur) = opened_device_id.lock() {
                *cur = actual_dev_id;
            }
            set_device_name(&shared, is_loopback, friendly_name.clone());
            diag::log_info(
                tag,
                &format!(
                    "Opened audio endpoint '{}' (event_mode={}, native_fb={}, {}Hz/{}ch/{}bit)",
                    friendly_name,
                    use_event_mode,
                    !active_fmt.passthrough_48k_s16_stereo,
                    active_fmt.sample_rate,
                    active_fmt.channels,
                    active_fmt.bits_per_sample
                ),
            );

            let session_opened_at = Instant::now();
            let mut last_pl_pid_poll = Instant::now();
            let mut last_non_silent_at = Instant::now();
            let mut pl_session_disconts: u32 = 0;

            while !stop.load(Ordering::Relaxed) {
                let ext_reopen = if is_loopback {
                    shared.reopen_sys.swap(false, Ordering::SeqCst)
                } else {
                    shared.reopen_mic.swap(false, Ordering::SeqCst)
                };
                if ext_reopen && is_loopback {
                    failed_pl_pid = None;
                }
                if reopen_local.swap(false, Ordering::SeqCst) || ext_reopen {
                    diag::log_info(
                        tag,
                        "Audio endpoint change / redetect detected; reopening stream",
                    );
                    break;
                }

                // Periodically track Process Loopback target app lifecycle (start / exit / restart)
                if pl_wanted && pl_supported && last_pl_pid_poll.elapsed() >= Duration::from_secs(1) {
                    last_pl_pid_poll = Instant::now();
                    let cur_pid = find_process_pid_by_exe_stem(process_loopback_target_exe);
                    if cur_pid.is_none() {
                        failed_pl_pid = None;
                    }
                    if should_switch_process_loopback(cur_pid, active_pl_pid, failed_pl_pid) {
                        diag::log_info(
                            tag,
                            &format!(
                                "Process Loopback target '{}' PID changed ({:?} -> {:?}); switching stream",
                                process_loopback_target_exe.trim(),
                                active_pl_pid,
                                cur_pid
                            ),
                        );
                        break;
                    }
                    // OBS #8064 pre-24H2 crackling mitigation: proactively recycle session during
                    // silence (works for BOTH SILENT-flagged packets AND zero-packet idle silence!)
                    // after 10 min or on repeated discontinuities.
                    if active_pl_pid.is_some()
                        && !pl_official_24h2
                        && (pl_session_disconts >= 10
                            || (session_opened_at.elapsed() >= Duration::from_secs(600)
                                && last_non_silent_at.elapsed() >= Duration::from_secs(2)))
                    {
                        diag::log_info(
                            tag,
                            "Pre-24H2 Process Loopback OBS #8064 guard: safely recycling session during silence",
                        );
                        break;
                    }
                }

                let mut packet_len = match cap_client.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(_) => {
                        diag::log_warn(tag, "Audio endpoint disconnected; reopening");
                        break;
                    }
                };

                if packet_len == 0 {
                    if use_event_mode {
                        if let Some(ev) = cap_event {
                            let handles = [ev, wake_event];
                            let wait_res = WaitForMultipleObjects(&handles, false, 100);
                            if wait_res == WAIT_OBJECT_0 {}
                        }
                    } else {
                        let _ = WaitForSingleObject(wake_event, 10);
                    }
                    continue;
                }

                while packet_len > 0 && !stop.load(Ordering::Relaxed) {
                    let mut data_ptr = std::ptr::null_mut();
                    let mut num_frames = 0u32;
                    let mut buf_flags = 0u32;
                    if cap_client
                        .GetBuffer(&mut data_ptr, &mut num_frames, &mut buf_flags, None, None)
                        .is_err()
                    {
                        break;
                    }

                    if num_frames > 0 && !paused.load(Ordering::Relaxed) {
                        if (buf_flags & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32)) != 0 {
                            resampler_state.has_prev = false;
                            pl_session_disconts = pl_session_disconts.saturating_add(1);
                            let counter = if is_loopback {
                                &shared.discontinuity_count_sys
                            } else {
                                &shared.discontinuity_count_mic
                            };
                            let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
                            if n == 1 || n % 50 == 0 {
                                diag::log_warn(
                                    tag,
                                    &format!("WASAPI DATA_DISCONTINUITY observed (count={})", n),
                                );
                            }
                        }
                        let is_silent = (buf_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0
                            || data_ptr.is_null();
                        if !is_silent {
                            last_non_silent_at = Instant::now();
                        }

                        if active_fmt.passthrough_48k_s16_stereo {
                            let sample_count = (num_frames as usize) * (AUDIO_CHANNELS as usize);
                            if is_silent {
                                queue.push_zeros(sample_count);
                            } else {
                                let slice = std::slice::from_raw_parts(
                                    data_ptr as *const i16,
                                    sample_count,
                                );
                                queue.push_slice(slice);
                            }
                        } else {
                            // Native format fallback: phase-continuous downmix/resample to 48kHz stereo i16
                            if is_silent {
                                let out_frames =
                                    resampler_state.advance_silent(num_frames as usize, active_fmt);
                                if out_frames > 0 {
                                    queue.push_zeros(out_frames * 2);
                                }
                            } else {
                                let frame_bytes = (active_fmt.channels as usize)
                                    * ((active_fmt.bits_per_sample as usize) / 8);
                                let raw_bytes = std::slice::from_raw_parts(
                                    data_ptr as *const u8,
                                    (num_frames as usize) * frame_bytes,
                                );
                                convert_native_audio_to_48k_stereo_i16(
                                    raw_bytes,
                                    num_frames as usize,
                                    active_fmt,
                                    &mut resampler_state,
                                    &mut resample_scratch,
                                );
                                queue.push_slice(&resample_scratch);
                            }
                        }
                    }

                    let _ = cap_client.ReleaseBuffer(num_frames);
                    packet_len = cap_client.GetNextPacketSize().unwrap_or(0);
                }
            }

            let _ = client.Stop();
        }

        if let (Some(en), Some(cb)) = (enumerator.as_ref(), notifier_iface.as_ref()) {
            let _ = en.UnregisterEndpointNotificationCallback(cb);
        }
        if is_loopback {
            if let Ok(mut h) = shared.wake_sys_handle.lock() {
                *h = 0;
            }
        } else if let Ok(mut h) = shared.wake_mic_handle.lock() {
            *h = 0;
        }
        if let Some(ev) = cap_event {
            let _ = CloseHandle(ev);
        }
        let _ = CloseHandle(wake_event);

        if com_ok {
            CoUninitialize();
        }
    }
}

/// Convert arbitrary native WASAPI PCM/Float32 audio (1..8 channels, 8k..192kHz) into 48kHz stereo i16
/// using phase-continuous interpolation across packets (zero clicks, zero long-term drift).
fn convert_native_audio_to_48k_stereo_i16(
    raw: &[u8],
    in_frames: usize,
    fmt: NativeAudioFormat,
    state: &mut NativeResamplerState,
    out: &mut Vec<i16>,
) {
    out.clear();
    if in_frames == 0 {
        return;
    }
    let ch = fmt.channels as usize;
    let bps = (fmt.bits_per_sample / 8).max(1) as usize;
    let stride = ch * bps;
    if raw.len() < in_frames * stride {
        return;
    }

    let read_sample = |frame_idx: usize, c: usize| -> f32 {
        let off = frame_idx * stride + c * bps;
        if fmt.is_float && bps == 4 {
            f32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]])
        } else if bps == 2 {
            i16::from_le_bytes([raw[off], raw[off + 1]]) as f32 / 32768.0
        } else if bps == 3 {
            let v = ((raw[off] as i32) | ((raw[off + 1] as i32) << 8) | ((raw[off + 2] as i32) << 16))
                << 8;
            (v >> 8) as f32 / 8_388_608.0
        } else if bps == 4 {
            i32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]) as f32
                / 2_147_483_648.0
        } else {
            (raw[off] as f32 - 128.0) / 128.0
        }
    };

    const SPEAKER_FRONT_CENTER: u32 = 0x04;
    const SPEAKER_LOW_FREQUENCY: u32 = 0x08;

    let downmix_frame = |frame_idx: usize| -> (f32, f32) {
        if ch == 1 {
            let m = read_sample(frame_idx, 0);
            (m, m)
        } else if ch == 2 {
            (read_sample(frame_idx, 0), read_sample(frame_idx, 1))
        } else if ch == 3 {
            let fl = read_sample(frame_idx, 0);
            let fr = read_sample(frame_idx, 1);
            let has_lfe_no_fc =
                (fmt.channel_mask & SPEAKER_LOW_FREQUENCY) != 0 && (fmt.channel_mask & SPEAKER_FRONT_CENTER) == 0;
            if has_lfe_no_fc {
                (soft_limit(fl), soft_limit(fr))
            } else {
                let fc = read_sample(frame_idx, 2) * 0.707;
                (soft_limit(fl + fc), soft_limit(fr + fc))
            }
        } else if ch == 4 {
            let fl = read_sample(frame_idx, 0);
            let fr = read_sample(frame_idx, 1);
            if (fmt.channel_mask & SPEAKER_FRONT_CENTER) != 0 {
                // 3.1 (FL, FR, FC, LFE)
                let fc = read_sample(frame_idx, 2) * 0.707;
                (soft_limit(fl + fc), soft_limit(fr + fc))
            } else {
                // Quadraphonic 4.0 (FL, FR, BL, BR)
                let bl = read_sample(frame_idx, 2) * 0.5;
                let br = read_sample(frame_idx, 3) * 0.5;
                (soft_limit(fl + bl), soft_limit(fr + br))
            }
        } else {
            // Standard 5.1 / 7.1 surround downmix to stereo (FL, FR, FC, LFE, BL/SL, BR/SR)
            let fl = read_sample(frame_idx, 0);
            let fr = read_sample(frame_idx, 1);
            let fc = read_sample(frame_idx, 2) * 0.707;
            let mut l = fl + fc;
            let mut r = fr + fc;
            // Surround pairs (skip LFE index 3)
            let mut idx = 4;
            while idx + 1 < ch {
                l += read_sample(frame_idx, idx) * 0.5;
                r += read_sample(frame_idx, idx + 1) * 0.5;
                idx += 2;
            }
            (soft_limit(l), soft_limit(r))
        }
    };

    if fmt.sample_rate == AUDIO_SAMPLE_RATE {
        out.reserve(in_frames * 2);
        let mut last = (0.0f32, 0.0f32);
        for i in 0..in_frames {
            last = downmix_frame(i);
            out.push((last.0.clamp(-1.0, 1.0) * 32767.0).round() as i16);
            out.push((last.1.clamp(-1.0, 1.0) * 32767.0).round() as i16);
        }
        state.prev_l = last.0;
        state.prev_r = last.1;
        state.has_prev = true;
        state.phase = 0.0;
    } else {
        let step = fmt.sample_rate as f64 / AUDIO_SAMPLE_RATE as f64;
        let est_out = ((in_frames as f64 / step).ceil() as usize + 2) * 2;
        out.reserve(est_out);

        let first = downmix_frame(0);
        let prev = if state.has_prev {
            (state.prev_l, state.prev_r)
        } else {
            first
        };
        let last_idx = in_frames - 1;
        let limit = (in_frames as f64) - 1e-9;

        // Continuous phase walk across [prev_frame (-1) .. in_frames - 1]
        while state.phase < limit {
            let (l, r) = if state.phase < 0.0 {
                let frac = (state.phase + 1.0).clamp(0.0, 1.0) as f32;
                (
                    prev.0 + (first.0 - prev.0) * frac,
                    prev.1 + (first.1 - prev.1) * frac,
                )
            } else {
                let i0 = (state.phase.floor() as usize).min(last_idx);
                let frac = (state.phase - i0 as f64) as f32;
                let (l0, r0) = downmix_frame(i0);
                if i0 < last_idx {
                    let (l1, r1) = downmix_frame(i0 + 1);
                    (l0 + (l1 - l0) * frac, r0 + (r1 - r0) * frac)
                } else {
                    (l0, r0)
                }
            };
            out.push((l.clamp(-1.0, 1.0) * 32767.0).round() as i16);
            out.push((r.clamp(-1.0, 1.0) * 32767.0).round() as i16);
            state.phase += step;
        }

        let last = downmix_frame(last_idx);
        state.prev_l = last.0;
        state.prev_r = last.1;
        state.has_prev = true;
        state.phase -= in_frames as f64;
    }
}

fn set_device_name(shared: &AudioSharedState, is_loopback: bool, name: String) {
    let target = if is_loopback {
        &shared.sys_device_name
    } else {
        &shared.mic_device_name
    };
    if let Ok(mut g) = target.lock() {
        *g = name;
    }
}

unsafe fn open_mm_device(
    enumerator_opt: Option<&IMMDeviceEnumerator>,
    is_loopback: bool,
    device_id: &str,
) -> Result<(IMMDevice, String, String), ()> {
    let owned_en;
    let enumerator = match enumerator_opt {
        Some(e) => e,
        None => {
            owned_en =
                CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|_| ())?;
            &owned_en
        }
    };

    let dev = if !device_id.is_empty() {
        let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        if let Ok(d) = enumerator.GetDevice(PCWSTR(wide.as_ptr())) {
            d
        } else {
            let flow = if is_loopback { eRender } else { eCapture };
            enumerator
                .GetDefaultAudioEndpoint(flow, eConsole)
                .map_err(|_| ())?
        }
    } else {
        let flow = if is_loopback { eRender } else { eCapture };
        enumerator
            .GetDefaultAudioEndpoint(flow, eConsole)
            .map_err(|_| ())?
    };

    let actual_id = dev
        .GetId()
        .map(|pw| {
            let s = pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pw.0 as *const _));
            s
        })
        .unwrap_or_default();

    let name = dev
        .OpenPropertyStore(STGM_READ)
        .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName))
        .and_then(|pv| {
            let pw = PropVariantToStringAlloc(&pv)?;
            let s = pw.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pw.0 as *const _));
            Ok(s)
        })
        .unwrap_or_else(|_| "Default Audio Device".to_string());

    Ok((dev, actual_id, name))
}

/// Exact rational AAC-LC packet timing (1024 samples @ 48 kHz = 21.3333... ms).
/// Eliminates cumulative 5.625 ms/hour integer truncation drift caused by fixed `213_333` ticks.
#[inline]
pub(crate) fn rational_aac_packet_timing(base_pts_100ns: i64, frame_idx: u64) -> (i64, i64) {
    let start_off =
        ((frame_idx as u128 * 1024u128 * 10_000_000u128) / AUDIO_SAMPLE_RATE as u128) as i64;
    let end_off =
        (((frame_idx + 1) as u128 * 1024u128 * 10_000_000u128) / AUDIO_SAMPLE_RATE as u128) as i64;
    (
        base_pts_100ns.saturating_add(start_off),
        (end_off - start_off).max(1),
    )
}

/// Rational AAC output PTS clock: keeps exact 0.000 ms/hr drift across continuous encoding
/// while re-anchoring cleanly on explicit flush or >250ms input timeline discontinuities.
#[derive(Debug, Default, Clone, Copy)]
struct AacPtsClock {
    stream_base_pts_100ns: Option<i64>,
    emitted_frames: u64,
    expected_next_in_pts_100ns: Option<i64>,
}

impl AacPtsClock {
    fn reset(&mut self) {
        self.stream_base_pts_100ns = None;
        self.emitted_frames = 0;
        self.expected_next_in_pts_100ns = None;
    }

    /// Returns `true` if `pts_100ns` jumped by >250ms relative to the prior input chunk
    /// (caller should flush the MFT before feeding the new discontinuous chunk).
    fn note_input(&mut self, pts_100ns: i64, dur_100ns: i64) -> bool {
        let mut jumped = false;
        if let Some(exp) = self.expected_next_in_pts_100ns {
            if pts_100ns.abs_diff(exp) > 2_500_000 {
                self.stream_base_pts_100ns = Some(pts_100ns);
                self.emitted_frames = 0;
                jumped = true;
            }
        }
        if self.stream_base_pts_100ns.is_none() {
            self.stream_base_pts_100ns = Some(pts_100ns);
        }
        self.expected_next_in_pts_100ns = Some(pts_100ns.saturating_add(dur_100ns.max(1)));
        jumped
    }

    fn next_packet_timing(&mut self, fallback_pts_100ns: i64) -> (i64, i64) {
        let base = self.stream_base_pts_100ns.unwrap_or(fallback_pts_100ns);
        let timing = rational_aac_packet_timing(base, self.emitted_frames);
        self.emitted_frames += 1;
        timing
    }
}

/// Compute the wall-clock wake time (in active nanoseconds from epoch) for `tick_idx`
/// anchored at `clock_base_ns` (0 at startup, or re-anchored to `active_now_ns` after
/// pause-resume / >250ms clock jumps when the ring buffers are cleared).
/// Adds `TARGET_BUFFER_FRAMES` so the oldest `CHUNK_FRAMES` in `SpscAudioRing` at wake time
/// correspond directly to `[clock_base_ns + tick_idx * chunk_dur .. +chunk_dur]`
/// (~0 ms A/V offset, priming on tick 0 without an initial 42.67 ms silence shift).
#[inline]
fn audio_tick_target_ns(clock_base_ns: u64, tick_idx: u64) -> u64 {
    let total_frames = (tick_idx + 1) as u128 * (CHUNK_FRAMES as u128) + (TARGET_BUFFER_FRAMES as u128);
    let sr = AUDIO_SAMPLE_RATE as u128;
    // Ceiling division guarantees at least `CHUNK_FRAMES + TARGET_BUFFER_FRAMES` have elapsed
    // at wake time without sub-nanosecond truncation causing a 1-frame priming miss on tick 0.
    let rel_ns = ((total_frames * 1_000_000_000u128 + (sr - 1)) / sr) as u64;
    clock_base_ns.saturating_add(rel_ns)
}

/// Exact rational chunk `(pts_100ns, dur_100ns)` anchored at `clock_base_ns`.
#[inline]
fn audio_tick_pts_and_dur_100ns(clock_base_ns: u64, tick_idx: u64) -> (i64, i64) {
    let sr = AUDIO_SAMPLE_RATE as u128;
    let cf = CHUNK_FRAMES as u128;
    let base_100ns = (clock_base_ns / 100) as i64;
    let rel_start = ((tick_idx as u128 * cf * 10_000_000u128) / sr) as i64;
    let rel_end = (((tick_idx + 1) as u128 * cf * 10_000_000u128) / sr) as i64;
    (base_100ns.saturating_add(rel_start), (rel_end - rel_start).max(1))
}

struct AacEncoder {
    mft: IMFTransform,
    in_sample: windows::Win32::Media::MediaFoundation::IMFSample,
    in_buf: windows::Win32::Media::MediaFoundation::IMFMediaBuffer,
    out_sample: Option<windows::Win32::Media::MediaFoundation::IMFSample>,
    provides_samples: bool,
    pts_clock: AacPtsClock,
    pub user_data: Vec<u8>,
}

impl AacEncoder {
    unsafe fn new(bitrate_bps: u32) -> Result<Self, String> {
        let mft: IMFTransform = CoCreateInstance(&CLSID_AAC_MFT_ENCODER, None, CLSCTX_ALL)
            .map_err(|e| format!("CoCreateInstance(AAC MFT): {}", e))?;

        let in_type: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
        in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(|e| format!("{e}"))?;
        in_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).map_err(|e| format!("{e}"))?;
        in_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).map_err(|e| format!("{e}"))?;
        in_type
            .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)
            .map_err(|e| format!("{e}"))?;
        in_type
            .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS as u32)
            .map_err(|e| format!("{e}"))?;
        in_type
            .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, (AUDIO_CHANNELS * 2) as u32)
            .map_err(|e| format!("{e}"))?;
        in_type
            .SetUINT32(
                &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                AUDIO_SAMPLE_RATE * (AUDIO_CHANNELS as u32) * 2,
            )
            .map_err(|e| format!("{e}"))?;
        mft.SetInputType(0, &in_type, 0)
            .map_err(|e| format!("AAC SetInputType: {}", e))?;

        let avg_bytes = bitrate_bps / 8;
        let out_type: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
        out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).map_err(|e| format!("{e}"))?;
        out_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC).map_err(|e| format!("{e}"))?;
        out_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).map_err(|e| format!("{e}"))?;
        out_type
            .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)
            .map_err(|e| format!("{e}"))?;
        out_type
            .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS as u32)
            .map_err(|e| format!("{e}"))?;
        out_type
            .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes)
            .map_err(|e| format!("{e}"))?;
        out_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0).map_err(|e| format!("{e}"))?;
        out_type
            .SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)
            .map_err(|e| format!("{e}"))?;
        mft.SetOutputType(0, &out_type, 0)
            .map_err(|e| format!("AAC SetOutputType: {}", e))?;

        let mut user_data = Vec::new();
        if let Ok(cur_out) = mft.GetOutputCurrentType(0) {
            if let Ok(len) = cur_out.GetBlobSize(&MF_MT_USER_DATA) {
                if len > 0 {
                    let mut buf = vec![0u8; len as usize];
                    let mut actual = 0u32;
                    if cur_out
                        .GetBlob(&MF_MT_USER_DATA, &mut buf, Some(&mut actual))
                        .is_ok()
                    {
                        buf.truncate(actual as usize);
                        user_data = buf;
                    }
                }
            }
        }

        let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

        let in_bytes = (CHUNK_SAMPLES * 2) as u32;
        let in_buf = MFCreateMemoryBuffer(in_bytes).map_err(|e| format!("AAC in_buf: {e}"))?;
        let in_sample = MFCreateSample().map_err(|e| format!("AAC in_sample: {e}"))?;
        in_sample
            .AddBuffer(&in_buf)
            .map_err(|e| format!("AAC AddBuffer: {e}"))?;

        let stream_info = mft.GetOutputStreamInfo(0).unwrap_or_default();
        let provides_samples =
            (stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let out_sample = if !provides_samples {
            let alloc_sz = stream_info.cbSize.max(8192);
            let s = MFCreateSample().map_err(|e| format!("AAC out_sample: {e}"))?;
            let b = MFCreateMemoryBuffer(alloc_sz).map_err(|e| format!("AAC out_buf: {e}"))?;
            s.AddBuffer(&b)
                .map_err(|e| format!("AAC out AddBuffer: {e}"))?;
            Some(s)
        } else {
            None
        };

        Ok(Self {
            mft,
            in_sample,
            in_buf,
            out_sample,
            provides_samples,
            pts_clock: AacPtsClock::default(),
            user_data,
        })
    }

    unsafe fn flush(&mut self) {
        self.pts_clock.reset();
        let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    }

    unsafe fn encode_pcm_into(
        &mut self,
        pcm: &[i16],
        pts_100ns: i64,
        dur_100ns: i64,
        out_packets: &mut AacPacketScratch,
    ) {
        out_packets.clear();
        if self.pts_clock.note_input(pts_100ns, dur_100ns) {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        let byte_len = (pcm.len() * 2) as u32;
        let mut ptr = std::ptr::null_mut();
        if self.in_buf.Lock(&mut ptr, None, None).is_ok() {
            std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, ptr, byte_len as usize);
            let _ = self.in_buf.Unlock();
            let _ = self.in_buf.SetCurrentLength(byte_len);
        } else {
            return;
        }

        let _ = self.in_sample.SetSampleTime(pts_100ns);
        let _ = self.in_sample.SetSampleDuration(dur_100ns);

        if self.mft.ProcessInput(0, &self.in_sample, 0).is_err() {
            return;
        }

        loop {
            let sample_opt = if !self.provides_samples {
                if let Some(ref s) = self.out_sample {
                    if let Ok(b) = s.GetBufferByIndex(0) {
                        let _ = b.SetCurrentLength(0);
                    }
                    Some(s.clone())
                } else {
                    None
                }
            } else {
                None
            };

            let mut out_data = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(sample_opt),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            let res = self
                .mft
                .ProcessOutput(0, std::slice::from_mut(&mut out_data), &mut status);
            let out_sample = std::mem::ManuallyDrop::into_inner(out_data.pSample);
            let _out_ev = std::mem::ManuallyDrop::into_inner(out_data.pEvents);

            match res {
                Ok(()) => {
                    if let Some(s) = out_sample {
                        if let Ok(mb) = s.ConvertToContiguousBuffer() {
                            let mut p = std::ptr::null_mut();
                            let mut clen = 0u32;
                            if mb.Lock(&mut p, None, Some(&mut clen)).is_ok() {
                                if !p.is_null() && clen > 0 {
                                    let slice = std::slice::from_raw_parts(p, clen as usize);
                                    let (out_pts, out_dur) =
                                        self.pts_clock.next_packet_timing(pts_100ns);
                                    out_packets.push(slice, out_pts, out_dur);
                                }
                                let _ = mb.Unlock();
                            }
                        }
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(_) => break,
            }
        }
    }
}

/// Optional pure-Rust RNNoise (`nnnoiseless`) stereo 48 kHz AI speech denoiser.
/// Instantiated ONLY when `capture_mic_audio && mic_dsp_enabled && mic_rnnoise_enabled`
/// (zero RAM & zero CPU overhead when disabled). Uses a small overlap accumulator bridging
/// ReplayRS's 2048-frame AAC chunks with RNNoise's fixed 480-frame (10 ms) neural blocks,
/// and automatically runs a single mono RNN pass when L == R (cutting CPU by ~50% on mono mics
/// and eliminating stereo gain drift).
struct RnnoiseStereoProcessor {
    state_l: Box<nnnoiseless::DenoiseState<'static>>,
    state_r: Option<Box<nnnoiseless::DenoiseState<'static>>>,
    in_l: VecDeque<f32>,
    in_r: VecDeque<f32>,
    out_l: VecDeque<f32>,
    out_r: VecDeque<f32>,
    blk_in: [f32; nnnoiseless::DenoiseState::FRAME_SIZE],
    blk_out: [f32; nnnoiseless::DenoiseState::FRAME_SIZE],
    stereo_active: bool,
}

impl RnnoiseStereoProcessor {
    fn new() -> Self {
        const FS: usize = nnnoiseless::DenoiseState::FRAME_SIZE; // 480 frames = 10ms @ 48kHz
        let mut out_l = VecDeque::with_capacity(CHUNK_FRAMES + FS);
        let mut out_r = VecDeque::with_capacity(CHUNK_FRAMES + FS);
        // Prime 10 ms algorithmic lookahead with zeros so every call emits exact N frames.
        out_l.resize(FS, 0.0);
        out_r.resize(FS, 0.0);
        Self {
            state_l: nnnoiseless::DenoiseState::new(),
            state_r: None,
            in_l: VecDeque::with_capacity(CHUNK_FRAMES + FS),
            in_r: VecDeque::with_capacity(CHUNK_FRAMES + FS),
            out_l,
            out_r,
            blk_in: [0.0; FS],
            blk_out: [0.0; FS],
            stereo_active: false,
        }
    }

    fn reset(&mut self) {
        const FS: usize = nnnoiseless::DenoiseState::FRAME_SIZE;
        self.state_l = nnnoiseless::DenoiseState::new();
        self.state_r = None;
        self.stereo_active = false;
        self.in_l.clear();
        self.in_r.clear();
        self.out_l.clear();
        self.out_r.clear();
        self.out_l.resize(FS, 0.0);
        self.out_r.resize(FS, 0.0);
    }

    /// Process stereo interleaved `f32` samples in `[-1.0, 1.0]` in-place.
    fn process_stereo_interleaved(&mut self, samples: &mut [f32]) {
        const FS: usize = nnnoiseless::DenoiseState::FRAME_SIZE;
        const SCALE_IN: f32 = 32768.0;
        const SCALE_OUT: f32 = 1.0 / 32768.0;

        if !self.stereo_active {
            let has_stereo_diff = samples.as_chunks::<2>().0.iter().any(|p| {
                let l = if p[0].is_finite() { p[0] } else { 0.0 };
                let r = if p[1].is_finite() { p[1] } else { 0.0 };
                (l - r).abs() > 1e-5
            });
            if has_stereo_diff {
                self.stereo_active = true;
                self.state_r = Some(nnnoiseless::DenoiseState::new());
                // Align R queues with L queues on mono -> stereo transition
                self.in_r = self.in_l.clone();
                self.out_r = self.out_l.clone();
            }
        }

        if !self.stereo_active {
            // Mono fast path: single RNN pass mirrored to L & R (~50% less CPU, zero L/R drift)
            for pair in samples.as_chunks::<2>().0 {
                let m = if pair[0].is_finite() {
                    pair[0].clamp(-1.0, 1.0) * SCALE_IN
                } else {
                    0.0
                };
                self.in_l.push_back(m);
            }
            while self.in_l.len() >= FS {
                for i in 0..FS {
                    self.blk_in[i] = self.in_l.pop_front().unwrap_or(0.0);
                }
                let _vad = self.state_l.process_frame(&mut self.blk_out, &self.blk_in);
                for &s in &self.blk_out {
                    self.out_l.push_back(if s.is_finite() {
                        (s * SCALE_OUT).clamp(-1.0, 1.0)
                    } else {
                        0.0
                    });
                }
            }
            for pair in samples.as_chunks_mut::<2>().0 {
                let v = self.out_l.pop_front().unwrap_or(0.0);
                pair[0] = v;
                pair[1] = v;
            }
            return;
        }

        for pair in samples.as_chunks::<2>().0 {
            let l = if pair[0].is_finite() {
                pair[0].clamp(-1.0, 1.0) * SCALE_IN
            } else {
                0.0
            };
            let r = if pair[1].is_finite() {
                pair[1].clamp(-1.0, 1.0) * SCALE_IN
            } else {
                0.0
            };
            self.in_l.push_back(l);
            self.in_r.push_back(r);
        }

        let state_r = self.state_r.get_or_insert_with(nnnoiseless::DenoiseState::new);
        while self.in_l.len() >= FS {
            for i in 0..FS {
                self.blk_in[i] = self.in_l.pop_front().unwrap_or(0.0);
            }
            let _vad_l = self.state_l.process_frame(&mut self.blk_out, &self.blk_in);
            for &s in &self.blk_out {
                self.out_l.push_back(if s.is_finite() {
                    (s * SCALE_OUT).clamp(-1.0, 1.0)
                } else {
                    0.0
                });
            }

            for i in 0..FS {
                self.blk_in[i] = self.in_r.pop_front().unwrap_or(0.0);
            }
            let _vad_r = state_r.process_frame(&mut self.blk_out, &self.blk_in);
            for &s in &self.blk_out {
                self.out_r.push_back(if s.is_finite() {
                    (s * SCALE_OUT).clamp(-1.0, 1.0)
                } else {
                    0.0
                });
            }
        }

        for pair in samples.as_chunks_mut::<2>().0 {
            pair[0] = self.out_l.pop_front().unwrap_or(0.0);
            pair[1] = self.out_r.pop_front().unwrap_or(0.0);
        }
    }
}

fn apply_mic_dsp_pipeline(
    mic_f32: &mut [f32],
    mic_dsp: &mut Option<MicDspChain>,
    mic_rnnoise: &mut Option<RnnoiseStereoProcessor>,
) {
    if let Some(ref mut dsp) = mic_dsp {
        if let Some(ref mut rn) = mic_rnnoise {
            // Optimal vocal chain: 80 Hz HPF -> RNNoise AI denoise -> Gate + Compressor + Limiter
            dsp.process_hpf_only(mic_f32);
            rn.process_stereo_interleaved(mic_f32);
            dsp.process_gate_comp_limiter(mic_f32);
        } else {
            dsp.process_stereo_interleaved(mic_f32);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_audio_clock_and_encode(
    epoch: Instant,
    paused_accum_ns: Arc<AtomicU64>,
    resume_gen: Arc<AtomicU32>,
    cap_sys: bool,
    cap_mic: bool,
    sys_vol: f32,
    mic_vol: f32,
    mic_dsp_enabled: bool,
    mic_rnnoise_enabled: bool,
    mic_gate_threshold_db: f32,
    track_mode: AudioTrackMode,
    bitrate_bps: u32,
    sys_buf: Arc<SpscAudioRing>,
    mic_buf: Arc<SpscAudioRing>,
    ring: Arc<Mutex<ReplayRingBuffer>>,
    last_error: Arc<Mutex<Option<String>>>,
    telemetry: Option<Arc<SharedTelemetry>>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    aac_ready_tx: std::sync::mpsc::Sender<()>,
) {
    let _rt_guard = crate::rt_prio::RtThreadGuard::enter(crate::rt_prio::RtProfile::ProAudio);
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();

        let mut three_tracks =
            cap_sys && cap_mic && track_mode == AudioTrackMode::MixedPlusSeparateThreeTracks;
        let mut separate = cap_sys && cap_mic && track_mode == AudioTrackMode::SeparateTwoTracks;
        let mut enc1 = match AacEncoder::new(bitrate_bps) {
            Ok(e) => e,
            Err(err) => {
                diag::log_error("aac_enc", &format!("Failed to initialize AAC encoder: {}", err));
                if let Ok(mut le) = last_error.lock() {
                    *le = Some(format!("AAC encoder init failed: {}", err));
                }
                let _ = aac_ready_tx.send(());
                if com_ok {
                    CoUninitialize();
                }
                return;
            }
        };
        let mut enc2 = if separate || three_tracks {
            match AacEncoder::new(bitrate_bps) {
                Ok(e) => Some(e),
                Err(err) => {
                    diag::log_warn(
                        "aac_enc",
                        &format!("Second AAC encoder failed (falling back to 1 track): {}", err),
                    );
                    separate = false;
                    three_tracks = false;
                    if let Ok(mut rb) = ring.lock() {
                        rb.meta.audio_tracks = 1;
                    }
                    None
                }
            }
        } else {
            None
        };
        let mut enc3 = if three_tracks {
            match AacEncoder::new(bitrate_bps) {
                Ok(e) => Some(e),
                Err(err) => {
                    diag::log_warn(
                        "aac_enc",
                        &format!("Third AAC encoder failed (falling back to 2 tracks): {}", err),
                    );
                    three_tracks = false;
                    separate = true;
                    if let Ok(mut rb) = ring.lock() {
                        rb.meta.audio_tracks = 2;
                    }
                    None
                }
            }
        } else {
            None
        };

        if !enc1.user_data.is_empty() {
            if let Ok(mut rb) = ring.lock() {
                rb.update_audio_user_data(enc1.user_data.clone());
            }
        }
        let _ = aac_ready_tx.send(());

        let htimer: Option<HANDLE> = CreateWaitableTimerExW(
            None,
            None,
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
        .ok();

        let mut mic_dsp = if cap_mic && mic_dsp_enabled {
            Some(MicDspChain::new(MicDspConfig {
                sample_rate: AUDIO_SAMPLE_RATE as f32,
                gate_threshold_db: mic_gate_threshold_db,
                ..MicDspConfig::default()
            }))
        } else {
            None
        };
        let mut mic_rnnoise = if cap_mic && mic_dsp_enabled && mic_rnnoise_enabled {
            diag::log_info("audio", "Pure-Rust RNNoise (nnnoiseless) AI speech denoiser enabled for mic");
            Some(RnnoiseStereoProcessor::new())
        } else {
            None
        };

        let sys_unity = (sys_vol - 1.0).abs() < 1e-4;
        let mic_direct_ok = (mic_vol - 1.0).abs() < 1e-4 && mic_dsp.is_none();
        let need_f32_sys = cap_sys && (!sys_unity || three_tracks || (cap_mic && !separate));
        let need_f32_mic = cap_mic && (!mic_direct_ok || three_tracks || (cap_sys && !separate));

        let mut sys_f32 = if need_f32_sys {
            vec![0.0f32; CHUNK_SAMPLES]
        } else {
            Vec::new()
        };
        let mut mic_f32 = if need_f32_mic {
            vec![0.0f32; CHUNK_SAMPLES]
        } else {
            Vec::new()
        };
        let mut pcm_out1 = vec![0i16; CHUNK_SAMPLES];
        let mut pcm_out2 = if separate || three_tracks {
            vec![0i16; CHUNK_SAMPLES]
        } else {
            Vec::new()
        };
        let mut pcm_out3 = if three_tracks {
            vec![0i16; CHUNK_SAMPLES]
        } else {
            Vec::new()
        };
        let mut pkts1 = AacPacketScratch::default();
        let mut pkts2 = AacPacketScratch::default();
        let mut pkts3 = AacPacketScratch::default();

        // Drift-free rational sample clock (2048 frames @ 48kHz = 42.666...ms), re-anchored to
        // `clock_base_ns` on resume/clock-jump so post-clear tick 0 always primes with 0ms offset.
        let mut clock_base_ns: u64 = 0;
        let mut tick_idx: u64 = 0;
        let mut was_paused = paused.load(Ordering::Relaxed);
        let mut seen_resume_gen = resume_gen.load(Ordering::Acquire);
        let mut meter_on = false;
        let mut sys_state = AudioPopState::new();
        let mut mic_state = AudioPopState::new();
        let mut scratch_i16 = vec![0i16; (CHUNK_FRAMES + 8) * (AUDIO_CHANNELS as usize)];
        let mut tmp_f32_i16 = vec![0i16; CHUNK_SAMPLES];

        while !stop.load(Ordering::Relaxed) {
            let cur_resume_gen = resume_gen.load(Ordering::Acquire);
            if paused.load(Ordering::Relaxed) {
                if !was_paused {
                    was_paused = true;
                    sys_state.reset();
                    mic_state.reset();
                    if let Some(ref mut d) = mic_dsp {
                        d.reset();
                    }
                    if let Some(ref mut rn) = mic_rnnoise {
                        rn.reset();
                    }
                    sys_buf.clear_consumer();
                    mic_buf.clear_consumer();
                    if let Some(ref shm) = telemetry {
                        if shm.is_ui_meter_active() {
                            shm.update_audio_peaks(0.0, 0.0, 0.0, 0.0);
                        }
                    }
                }
                thread::sleep(Duration::from_millis(40));
                continue;
            } else if was_paused || cur_resume_gen != seen_resume_gen {
                was_paused = false;
                sys_state.reset();
                mic_state.reset();
                if let Some(ref mut d) = mic_dsp {
                    d.reset();
                }
                if let Some(ref mut rn) = mic_rnnoise {
                    rn.reset();
                }
                seen_resume_gen = cur_resume_gen;
                sys_buf.clear_consumer();
                mic_buf.clear_consumer();
                enc1.flush();
                if let Some(ref mut e2) = enc2 {
                    e2.flush();
                }
                if let Some(ref mut e3) = enc3 {
                    e3.flush();
                }
                let p_ns = paused_accum_ns.load(Ordering::Acquire);
                let active_ns = (Instant::now().duration_since(epoch).as_nanos() as u64)
                    .saturating_sub(p_ns);
                clock_base_ns = active_ns;
                tick_idx = 0;
            }

            let p_ns = paused_accum_ns.load(Ordering::Acquire);
            let target_ns = audio_tick_target_ns(clock_base_ns, tick_idx);
            let active_now_ns = (Instant::now().duration_since(epoch).as_nanos() as u64)
                .saturating_sub(p_ns);

            if target_ns > active_now_ns + 250_000_000 || active_now_ns > target_ns + 250_000_000 {
                // Clock jump (>250ms, e.g., system stall or sleep/wake): flush AAC encoders and
                // re-anchor `clock_base_ns` to `active_now_ns` so post-jump tick 0 primes with 0ms offset.
                sys_state.reset();
                mic_state.reset();
                if let Some(ref mut d) = mic_dsp {
                    d.reset();
                }
                if let Some(ref mut rn) = mic_rnnoise {
                    rn.reset();
                }
                sys_buf.clear_consumer();
                mic_buf.clear_consumer();
                enc1.flush();
                if let Some(ref mut e2) = enc2 {
                    e2.flush();
                }
                if let Some(ref mut e3) = enc3 {
                    e3.flush();
                }
                clock_base_ns = active_now_ns;
                tick_idx = 0;
                diag::log_warn(
                    "audio",
                    &format!(
                        "Audio clock resynced after >250ms jump (new base_ms={})",
                        clock_base_ns / 1_000_000
                    ),
                );
                continue;
            } else if target_ns > active_now_ns {
                let rem_ns = target_ns - active_now_ns;
                let partial_wait = rem_ns > 120_000_000;
                let wait_ns = rem_ns.min(120_000_000);
                if let Some(ht) = htimer {
                    let due_100ns = -((wait_ns / 100).max(1) as i64);
                    if SetWaitableTimer(ht, &due_100ns, 0, None, None, false).is_ok() {
                        WaitForSingleObject(ht, 150);
                    } else {
                        thread::sleep(Duration::from_nanos(wait_ns));
                    }
                } else {
                    thread::sleep(Duration::from_nanos(wait_ns));
                }
                if partial_wait {
                    continue;
                }
            }

            if stop.load(Ordering::Relaxed) || paused.load(Ordering::Relaxed) {
                continue;
            }

            let (pts_100ns, chunk_dur_100ns) = audio_tick_pts_and_dur_100ns(clock_base_ns, tick_idx);
            // Poll UI meter heartbeat at ~5Hz (every 5th tick) to avoid per-tick SystemTime syscalls
            if tick_idx % 5 == 0 {
                meter_on = telemetry
                    .as_ref()
                    .map(|s| s.is_ui_meter_active())
                    .unwrap_or(false);
            }
            tick_idx += 1;

            let (sys_l, sys_r, mic_l, mic_r);

            if three_tracks {
                // 3-Track MP4: Track 1 = Mixed All (default=1), Track 2 = System Audio, Track 3 = Microphone
                let sl_sr = pop_chunk_f32(
                    &sys_buf,
                    &mut sys_f32,
                    &mut tmp_f32_i16,
                    &mut scratch_i16,
                    sys_vol,
                    meter_on,
                    &mut sys_state,
                );
                let mut ml_mr = pop_chunk_f32(
                    &mic_buf,
                    &mut mic_f32,
                    &mut tmp_f32_i16,
                    &mut scratch_i16,
                    mic_vol,
                    meter_on && mic_dsp.is_none(),
                    &mut mic_state,
                );
                if mic_dsp.is_some() {
                    apply_mic_dsp_pipeline(&mut mic_f32, &mut mic_dsp, &mut mic_rnnoise);
                    if meter_on {
                        ml_mr = peak_stereo_f32(&mic_f32);
                    }
                }
                sys_l = sl_sr.0;
                sys_r = sl_sr.1;
                mic_l = ml_mr.0;
                mic_r = ml_mr.1;

                for i in 0..CHUNK_SAMPLES {
                    let mixed = soft_limit(sys_f32[i] + mic_f32[i]);
                    pcm_out1[i] = (mixed * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
                }
                f32_to_i16_single_clip(&sys_f32, &mut pcm_out2);
                f32_to_i16_single_clip(&mic_f32, &mut pcm_out3);

                enc1.encode_pcm_into(&pcm_out1, pts_100ns, chunk_dur_100ns, &mut pkts1);
                if let Some(ref mut e2) = enc2 {
                    e2.encode_pcm_into(&pcm_out2, pts_100ns, chunk_dur_100ns, &mut pkts2);
                } else {
                    pkts2.clear();
                }
                if let Some(ref mut e3) = enc3 {
                    e3.encode_pcm_into(&pcm_out3, pts_100ns, chunk_dur_100ns, &mut pkts3);
                } else {
                    pkts3.clear();
                }
                if !pkts1.is_empty() || !pkts2.is_empty() || !pkts3.is_empty() {
                    if let Ok(mut rb) = ring.lock() {
                        for (bytes, pts, dur) in pkts1.iter() {
                            rb.push_audio_slice(0, bytes, pts, dur);
                        }
                        for (bytes, pts, dur) in pkts2.iter() {
                            rb.push_audio_slice(1, bytes, pts, dur);
                        }
                        for (bytes, pts, dur) in pkts3.iter() {
                            rb.push_audio_slice(2, bytes, pts, dur);
                        }
                    }
                    pkts1.clear();
                    pkts2.clear();
                    pkts3.clear();
                }
            } else if separate {
                let sl_sr = if sys_unity {
                    pop_chunk_i16_direct(
                        &sys_buf,
                        &mut pcm_out1,
                        &mut scratch_i16,
                        meter_on,
                        &mut sys_state,
                    )
                } else {
                    let pk = pop_chunk_f32(
                        &sys_buf,
                        &mut sys_f32,
                        &mut tmp_f32_i16,
                        &mut scratch_i16,
                        sys_vol,
                        meter_on,
                        &mut sys_state,
                    );
                    f32_to_i16_single_clip(&sys_f32, &mut pcm_out1);
                    pk
                };
                let ml_mr = if mic_direct_ok {
                    pop_chunk_i16_direct(
                        &mic_buf,
                        &mut pcm_out2,
                        &mut scratch_i16,
                        meter_on,
                        &mut mic_state,
                    )
                } else {
                    let mut pk = pop_chunk_f32(
                        &mic_buf,
                        &mut mic_f32,
                        &mut tmp_f32_i16,
                        &mut scratch_i16,
                        mic_vol,
                        meter_on && mic_dsp.is_none(),
                        &mut mic_state,
                    );
                    if mic_dsp.is_some() {
                        apply_mic_dsp_pipeline(&mut mic_f32, &mut mic_dsp, &mut mic_rnnoise);
                        if meter_on {
                            pk = peak_stereo_f32(&mic_f32);
                        }
                    }
                    f32_to_i16_single_clip(&mic_f32, &mut pcm_out2);
                    pk
                };
                sys_l = sl_sr.0;
                sys_r = sl_sr.1;
                mic_l = ml_mr.0;
                mic_r = ml_mr.1;

                enc1.encode_pcm_into(&pcm_out1, pts_100ns, chunk_dur_100ns, &mut pkts1);
                if let Some(ref mut e2) = enc2 {
                    e2.encode_pcm_into(&pcm_out2, pts_100ns, chunk_dur_100ns, &mut pkts2);
                } else {
                    pkts2.clear();
                }
                if !pkts1.is_empty() || !pkts2.is_empty() {
                    if let Ok(mut rb) = ring.lock() {
                        for (bytes, pts, dur) in pkts1.iter() {
                            rb.push_audio_slice(0, bytes, pts, dur);
                        }
                        for (bytes, pts, dur) in pkts2.iter() {
                            rb.push_audio_slice(1, bytes, pts, dur);
                        }
                    }
                    pkts1.clear();
                    pkts2.clear();
                }
            } else {
                match (cap_sys, cap_mic) {
                    (true, false) => {
                        let pk = if sys_unity {
                            // Zero-float fast path: direct slice copy i16 -> AAC input buffer!
                            pop_chunk_i16_direct(
                                &sys_buf,
                                &mut pcm_out1,
                                &mut scratch_i16,
                                meter_on,
                                &mut sys_state,
                            )
                        } else {
                            let p = pop_chunk_f32(
                                &sys_buf,
                                &mut sys_f32,
                                &mut tmp_f32_i16,
                                &mut scratch_i16,
                                sys_vol,
                                meter_on,
                                &mut sys_state,
                            );
                            f32_to_i16_single_clip(&sys_f32, &mut pcm_out1);
                            p
                        };
                        sys_l = pk.0;
                        sys_r = pk.1;
                        mic_l = 0.0;
                        mic_r = 0.0;
                    }
                    (false, true) => {
                        let pk = if mic_direct_ok {
                            pop_chunk_i16_direct(
                                &mic_buf,
                                &mut pcm_out1,
                                &mut scratch_i16,
                                meter_on,
                                &mut mic_state,
                            )
                        } else {
                            let mut p = pop_chunk_f32(
                                &mic_buf,
                                &mut mic_f32,
                                &mut tmp_f32_i16,
                                &mut scratch_i16,
                                mic_vol,
                                meter_on && mic_dsp.is_none(),
                                &mut mic_state,
                            );
                            if mic_dsp.is_some() {
                                apply_mic_dsp_pipeline(&mut mic_f32, &mut mic_dsp, &mut mic_rnnoise);
                                if meter_on {
                                    p = peak_stereo_f32(&mic_f32);
                                }
                            }
                            f32_to_i16_single_clip(&mic_f32, &mut pcm_out1);
                            p
                        };
                        sys_l = 0.0;
                        sys_r = 0.0;
                        mic_l = pk.0;
                        mic_r = pk.1;
                    }
                    (true, true) => {
                        let sl_sr = pop_chunk_f32(
                            &sys_buf,
                            &mut sys_f32,
                            &mut tmp_f32_i16,
                            &mut scratch_i16,
                            sys_vol,
                            meter_on,
                            &mut sys_state,
                        );
                        let mut ml_mr = pop_chunk_f32(
                            &mic_buf,
                            &mut mic_f32,
                            &mut tmp_f32_i16,
                            &mut scratch_i16,
                            mic_vol,
                            meter_on && mic_dsp.is_none(),
                            &mut mic_state,
                        );
                        if mic_dsp.is_some() {
                            apply_mic_dsp_pipeline(&mut mic_f32, &mut mic_dsp, &mut mic_rnnoise);
                            if meter_on {
                                ml_mr = peak_stereo_f32(&mic_f32);
                            }
                        }
                        sys_l = sl_sr.0;
                        sys_r = sl_sr.1;
                        mic_l = ml_mr.0;
                        mic_r = ml_mr.1;
                        for i in 0..CHUNK_SAMPLES {
                            let s = soft_limit(sys_f32[i] + mic_f32[i]);
                            pcm_out1[i] = (s * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
                        }
                    }
                    (false, false) => {
                        pcm_out1.fill(0);
                        sys_l = 0.0;
                        sys_r = 0.0;
                        mic_l = 0.0;
                        mic_r = 0.0;
                    }
                }

                enc1.encode_pcm_into(&pcm_out1, pts_100ns, chunk_dur_100ns, &mut pkts1);
                if !pkts1.is_empty() {
                    if let Ok(mut rb) = ring.lock() {
                        for (bytes, pts, dur) in pkts1.iter() {
                            rb.push_audio_slice(0, bytes, pts, dur);
                        }
                    }
                    pkts1.clear();
                }
            }

            if meter_on {
                if let Some(ref shm) = telemetry {
                    shm.update_audio_peaks(sys_l, sys_r, mic_l, mic_r);
                }
            }
        }

        if let Some(ht) = htimer {
            let _ = CloseHandle(ht);
        }
        if com_ok {
            CoUninitialize();
        }
    }
}

// Adaptive audio clock-drift & anti-skip buffer controller.
//
// USB DACs (e.g. 48kHz/44.1kHz endpoints) and Windows QPC (`Instant::now()`) run on independent
// hardware crystals that commonly differ by 50..1000 ppm. Previously, a single 1-sample underrun
// cleared `primed = false`, forcing the next tick to output 42.67ms of pure dead silence every
// ~23-90 seconds (audible periodic skips).
//
// Now we maintain a compact ~22ms target cushion (offset-compensated in `audio_tick_target_ns`
// for ~0ms A/V sync) and apply inaudible ±1..4 stereo-frame linear micro-stretching/compression
// whenever the smoothed buffer depth drifts outside [11ms..32ms].
// Inside the healthy deadband, the zero-float direct slice copy fast path is preserved.
const TARGET_BUFFER_FRAMES: usize = 1056; // 22ms @ 48kHz
const INITIAL_PRIME_CUSHION_SAMPLES: usize = TARGET_BUFFER_FRAMES * (AUDIO_CHANNELS as usize);
const REPRIME_CUSHION_SAMPLES: usize = 960 * (AUDIO_CHANNELS as usize); // 20ms quick resume after true silence
const LOW_DRIFT_FRAMES: f32 = 528.0; // 11ms
const HIGH_DRIFT_FRAMES: f32 = 1536.0; // 32ms
const DRIFT_WINDOW_TICKS: u32 = 24; // ~1.024s minimum-queue-depth measurement window
const TINY_UNDERRUN_STRETCH_MAX: usize = 12; // <=0.25ms shortfall: micro-stretch seamlessly instead of fading to silence
const FADE_FRAMES: usize = 32; // ~0.67ms de-click ramp

#[derive(Debug, Clone, Copy)]
struct AudioPopState {
    primed: bool,
    ever_primed: bool,
    ema_frames: f32,
    min_window_frames: usize,
    window_ticks: u32,
    last_adj: isize,
    need_fade_in: bool,
    last_l: i16,
    last_r: i16,
}

impl AudioPopState {
    fn new() -> Self {
        Self {
            primed: false,
            ever_primed: false,
            ema_frames: TARGET_BUFFER_FRAMES as f32,
            min_window_frames: usize::MAX,
            window_ticks: 0,
            last_adj: 0,
            need_fade_in: true,
            last_l: 0,
            last_r: 0,
        }
    }

    fn reset(&mut self) {
        *self = Self::new();
    }

    /// Decide how many input stereo frames to pull from the lock-free ring to synthesize `out_frames`.
    /// Uses a 1-second rolling minimum queue depth + low-bandwidth EMA to prevent pitch wobble under
    /// normal WASAPI packet sawtooth jitter while tracking USB crystal clock drift smoothly.
    /// Returns `None` if waiting for initial/post-silence priming (caller should output silence).
    fn plan_consume_frames(&mut self, avail_samples: usize, out_frames: usize) -> Option<usize> {
        let out_samples = out_frames * (AUDIO_CHANNELS as usize);
        if !self.primed {
            let cushion = if self.ever_primed {
                REPRIME_CUSHION_SAMPLES
            } else {
                INITIAL_PRIME_CUSHION_SAMPLES
            };
            if avail_samples >= out_samples + cushion {
                self.primed = true;
                self.ever_primed = true;
                self.need_fade_in = true;
                self.ema_frames = ((avail_samples - out_samples) / 2) as f32;
                self.min_window_frames = usize::MAX;
                self.window_ticks = 0;
                self.last_adj = 0;
            } else {
                return None;
            }
        }

        let avail_frames = avail_samples / 2;
        if avail_frames == 0 {
            // Queue drained all the way to empty (true WASAPI silence/idle): drop to re-prime
            // wait immediately so the next sound onset does NOT get chopped into a tiny burst + silence!
            self.primed = false;
            self.ema_frames = 0.0;
            self.min_window_frames = usize::MAX;
            self.window_ticks = 0;
            self.last_adj = 0;
            self.need_fade_in = true;
            return Some(0);
        }

        if avail_frames < out_frames {
            self.ema_frames = 0.0;
            self.min_window_frames = 0;
            self.window_ticks = 0;
            self.last_adj = 0;
            if avail_frames + TINY_UNDERRUN_STRETCH_MAX >= out_frames {
                // Micro-shortfall (<=12 frames = 0.25ms): seamlessly stretch to out_frames with
                // zero silence gap and zero fade-out click!
                return Some(avail_frames);
            }
            // Genuine partial underrun: consume what exists with smooth fade-out tail,
            // keep `primed = true` so the next tick immediately resumes without a 43ms hole!
            self.need_fade_in = true;
            return Some(avail_frames);
        }

        let rem_frames = avail_frames - out_frames;
        let rem_f = rem_frames as f32;
        self.min_window_frames = self.min_window_frames.min(rem_frames);
        self.window_ticks += 1;

        // Low-bandwidth minimum-queue-depth update: react once per ~1s window during healthy jitter,
        // or immediately damp toward danger thresholds so sudden spikes/drains never underrun/overflow.
        if rem_f < 432.0 || rem_f > 3840.0 {
            self.ema_frames = self.ema_frames * 0.70 + rem_f * 0.30;
            self.min_window_frames = usize::MAX;
            self.window_ticks = 0;
        } else if self.window_ticks >= DRIFT_WINDOW_TICKS {
            let win_min = self.min_window_frames as f32;
            self.ema_frames = self.ema_frames * 0.70 + win_min * 0.30;
            self.min_window_frames = usize::MAX;
            self.window_ticks = 0;
        }

        // Gentle PLL-like rate trim: ±1 frame per 2048 = ±488ppm (<0.008 semitone, inaudible)
        // across [432..528] / [1536..2400], escalating only during severe recovery or extreme drift.
        let adj: isize = if self.ema_frames < 312.0 {
            -4
        } else if self.ema_frames < 432.0 {
            -2
        } else if self.ema_frames < LOW_DRIFT_FRAMES {
            -1
        } else if self.ema_frames > 3840.0 {
            4
        } else if self.ema_frames > 2400.0 {
            2
        } else if self.ema_frames > HIGH_DRIFT_FRAMES {
            1
        } else {
            0
        };
        self.last_adj = adj;

        let target = (out_frames as isize + adj).max(1) as usize;
        Some(target.min(avail_frames))
    }
}

#[inline]
fn resample_i16_stereo_linear(
    src: &[i16],
    in_frames: usize,
    prev_l: i16,
    prev_r: i16,
    out: &mut [i16],
    out_frames: usize,
) {
    if in_frames == 0 || out_frames == 0 {
        out.fill(0);
        return;
    }
    let ratio = in_frames as f64 / out_frames as f64;
    for i in 0..out_frames {
        let pos = (i as f64 + 1.0) * ratio - 1.0;
        let (l, r) = if pos <= 0.0 {
            let frac = (pos + 1.0).clamp(0.0, 1.0) as f32;
            let l0 = prev_l as f32;
            let r0 = prev_r as f32;
            let l1 = src[0] as f32;
            let r1 = src[1] as f32;
            (l0 + (l1 - l0) * frac, r0 + (r1 - r0) * frac)
        } else {
            let idx = (pos as usize).min(in_frames - 1);
            let next = (idx + 1).min(in_frames - 1);
            let frac = (pos - idx as f64) as f32;
            let l0 = src[idx * 2] as f32;
            let r0 = src[idx * 2 + 1] as f32;
            let l1 = src[next * 2] as f32;
            let r1 = src[next * 2 + 1] as f32;
            (l0 + (l1 - l0) * frac, r0 + (r1 - r0) * frac)
        };
        out[i * 2] = l.round().clamp(-32768.0, 32767.0) as i16;
        out[i * 2 + 1] = r.round().clamp(-32768.0, 32767.0) as i16;
    }
}

#[inline]
fn apply_fade_in_i16(out: &mut [i16], valid_frames: usize) {
    let n = FADE_FRAMES.min(valid_frames);
    if n == 0 {
        return;
    }
    let denom = n as f32;
    for i in 0..n {
        let g = (i as f32) / denom;
        out[i * 2] = (out[i * 2] as f32 * g).round() as i16;
        out[i * 2 + 1] = (out[i * 2 + 1] as f32 * g).round() as i16;
    }
}

#[inline]
fn apply_fade_out_i16(out: &mut [i16], valid_frames: usize) {
    let n = FADE_FRAMES.min(valid_frames);
    if n == 0 {
        return;
    }
    let start = valid_frames - n;
    let denom = n as f32;
    for k in 0..n {
        let g = (n - 1 - k) as f32 / denom;
        let idx = (start + k) * 2;
        out[idx] = (out[idx] as f32 * g).round() as i16;
        out[idx + 1] = (out[idx + 1] as f32 * g).round() as i16;
    }
}

/// Zero-float fast path for steady-state unity gain, with lock-free SPSC consumption,
/// adaptive minimum-depth drift compensation, and click-free fade edges on silence/underruns.
fn pop_chunk_i16_direct(
    queue: &Arc<SpscAudioRing>,
    out: &mut [i16],
    scratch: &mut Vec<i16>,
    compute_peaks: bool,
    state: &mut AudioPopState,
) -> (f32, f32) {
    let out_frames = out.len() / 2;
    let prev_l = state.last_l;
    let prev_r = state.last_r;
    let was_need_fade_in = state.need_fade_in;

    let mut consumed_frames = 0usize;
    let mut is_fast_exact = false;
    let mut priming_wait = false;
    let mut is_partial_underrun = false;

    let avail_samples = queue.available();
    let avail_before = avail_samples / 2;
    match state.plan_consume_frames(avail_samples, out_frames) {
        None => {
            priming_wait = true;
        }
        Some(0) => {
            consumed_frames = 0;
        }
        Some(n) if n == out_frames => {
            let got = queue.pop_into(out);
            consumed_frames = got / 2;
            is_fast_exact = consumed_frames == out_frames;
        }
        Some(n) => {
            is_partial_underrun =
                avail_before < out_frames && avail_before + TINY_UNDERRUN_STRETCH_MAX < out_frames;
            let need_samples = n * 2;
            if scratch.len() < need_samples {
                scratch.resize(need_samples, 0);
            }
            let got = queue.pop_into(&mut scratch[..need_samples]);
            consumed_frames = got / 2;
        }
    }

    if priming_wait || consumed_frames == 0 {
        out.fill(0);
        state.last_l = 0;
        state.last_r = 0;
        return (0.0, 0.0);
    }

    let valid_frames = if is_fast_exact {
        out_frames
    } else if is_partial_underrun {
        // Genuine partial underrun: copy available tail, apply smooth fade-out, zero rest
        let avail_samples = consumed_frames * 2;
        out[..avail_samples].copy_from_slice(&scratch[..avail_samples]);
        apply_fade_out_i16(out, consumed_frames);
        out[avail_samples..].fill(0);
        consumed_frames
    } else {
        // Active drift compensation (e.g. 2047 or 2049 -> 2048 frames)
        resample_i16_stereo_linear(
            &scratch[..consumed_frames * 2],
            consumed_frames,
            prev_l,
            prev_r,
            out,
            out_frames,
        );
        out_frames
    };

    if was_need_fade_in && valid_frames > 0 {
        apply_fade_in_i16(out, valid_frames);
        if valid_frames == out_frames {
            state.need_fade_in = false;
        }
    }

    if valid_frames == out_frames && out.len() >= 2 {
        state.last_l = out[out.len() - 2];
        state.last_r = out[out.len() - 1];
    } else {
        state.last_l = 0;
        state.last_r = 0;
    }

    if !compute_peaks {
        return (0.0, 0.0);
    }

    let mut max_l: u16 = 0;
    let mut max_r: u16 = 0;
    for pair in out[..valid_frames * 2].chunks_exact(2) {
        let al = pair[0].unsigned_abs();
        let ar = pair[1].unsigned_abs();
        if al > max_l {
            max_l = al;
        }
        if ar > max_r {
            max_r = ar;
        }
    }
    (
        (max_l as f32 / 32768.0).clamp(0.0, 1.0),
        (max_r as f32 / 32768.0).clamp(0.0, 1.0),
    )
}

/// Pop stereo-aligned samples with adaptive drift compensation into normalized `f32` (`gain`-scaled),
/// using caller-provided `tmp_i16` to avoid per-tick heap allocations.
fn pop_chunk_f32(
    queue: &Arc<SpscAudioRing>,
    out: &mut [f32],
    tmp_i16: &mut [i16],
    scratch: &mut Vec<i16>,
    gain: f32,
    compute_peaks: bool,
    state: &mut AudioPopState,
) -> (f32, f32) {
    let _ = pop_chunk_i16_direct(queue, tmp_i16, scratch, false, state);

    let scale = gain / 32768.0;
    for (dst, &src) in out.iter_mut().zip(tmp_i16.iter()) {
        *dst = src as f32 * scale;
    }

    if !compute_peaks {
        return (0.0, 0.0);
    }

    peak_stereo_f32(out)
}

#[inline]
fn peak_stereo_f32(samples: &[f32]) -> (f32, f32) {
    let mut peak_l = 0.0f32;
    let mut peak_r = 0.0f32;
    for pair in samples.chunks_exact(2) {
        let al = pair[0].abs();
        let ar = pair[1].abs();
        if al > peak_l {
            peak_l = al;
        }
        if ar > peak_r {
            peak_r = ar;
        }
    }
    (peak_l.clamp(0.0, 1.0), peak_r.clamp(0.0, 1.0))
}

#[inline]
fn soft_limit(x: f32) -> f32 {
    let ax = x.abs();
    if ax <= 0.92 {
        x
    } else {
        let excess = ax - 0.92;
        let limited = 0.92 + 0.08 * (excess / (0.08 + excess));
        limited.copysign(x)
    }
}

fn f32_to_i16_single_clip(src: &[f32], dst: &mut [i16]) {
    for (s, d) in src.iter().zip(dst.iter_mut()) {
        let v = soft_limit(*s);
        *d = (v * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_fallback_converts_bt_16k_mono_and_surround_float() {
        // 1. Bluetooth HFP 16kHz mono PCM16 -> 48kHz stereo (3x frames)
        let fmt_bt = NativeAudioFormat {
            sample_rate: 16_000,
            channels: 1,
            bits_per_sample: 16,
            is_float: false,
            channel_mask: 0x04,
            passthrough_48k_s16_stereo: false,
        };
        let mut raw_bt = Vec::new();
        for _ in 0..160 {
            raw_bt.extend_from_slice(&16384i16.to_le_bytes());
        }
        let mut out = Vec::new();
        let mut st_bt = NativeResamplerState::default();
        convert_native_audio_to_48k_stereo_i16(&raw_bt, 160, fmt_bt, &mut st_bt, &mut out);
        assert_eq!(out.len(), 480 * 2);
        assert!((out[0] - 16384).abs() <= 2);
        assert_eq!(out[0], out[1]);

        // 2. 48kHz 5.1 Surround Float32 -> 48kHz stereo i16
        let fmt_51 = NativeAudioFormat {
            sample_rate: 48_000,
            channels: 6,
            bits_per_sample: 32,
            is_float: true,
            channel_mask: 0x3F,
            passthrough_48k_s16_stereo: false,
        };
        let mut raw_51 = Vec::new();
        for _ in 0..10 {
            for val in [0.5f32, 0.25f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32] {
                raw_51.extend_from_slice(&val.to_le_bytes());
            }
        }
        let mut st_51 = NativeResamplerState::default();
        convert_native_audio_to_48k_stereo_i16(&raw_51, 10, fmt_51, &mut st_51, &mut out);
        assert_eq!(out.len(), 20);
        assert!(out[0] > 15_000 && out[1] > 7_000 && out[0] > out[1]);

        // 3. 4-channel Quadraphonic (FL, FR, BL, BR) preserves Back-Right instead of dropping as LFE
        let fmt_quad = NativeAudioFormat {
            sample_rate: 48_000,
            channels: 4,
            bits_per_sample: 32,
            is_float: true,
            channel_mask: 0x33, // FL | FR | BL | BR (no FC)
            passthrough_48k_s16_stereo: false,
        };
        let mut raw_quad = Vec::new();
        for val in [0.0f32, 0.0f32, 0.0f32, 0.8f32] {
            raw_quad.extend_from_slice(&val.to_le_bytes());
        }
        let mut st_q = NativeResamplerState::default();
        convert_native_audio_to_48k_stereo_i16(&raw_quad, 1, fmt_quad, &mut st_q, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], 0, "Quad BR should not bleed into Left");
        assert!(out[1] > 12_000, "Quad BR must be preserved on Right, got {}", out[1]);

        // 4. Zero-drift 44.1kHz -> 48kHz across 100 packets of 448 frames (44,800 in -> 48,761.9 out)
        let fmt_441 = NativeAudioFormat {
            sample_rate: 44_100,
            channels: 2,
            bits_per_sample: 16,
            is_float: false,
            channel_mask: 0x03,
            passthrough_48k_s16_stereo: false,
        };
        let raw_448 = vec![0u8; 448 * 4];
        let mut st_441 = NativeResamplerState::default();
        let mut total_out_frames = 0usize;
        for _ in 0..100 {
            convert_native_audio_to_48k_stereo_i16(&raw_448, 448, fmt_441, &mut st_441, &mut out);
            total_out_frames += out.len() / 2;
        }
        let expected = (44_800.0_f64 * 48_000.0 / 44_100.0).round() as isize;
        assert!(
            (total_out_frames as isize - expected).abs() <= 1,
            "44.1kHz resampler drifted! got {} vs expected {}",
            total_out_frames,
            expected
        );
    }

    #[test]
    fn spsc_audio_ring_wraparound_and_concurrent_integrity() {
        let ring = Arc::new(SpscAudioRing::new());
        // Single-thread wraparound check
        let chunk_a: Vec<i16> = (0..10_000i16).collect();
        assert_eq!(ring.push_slice(&chunk_a), 10_000);
        let mut read_a = vec![0i16; 10_000];
        assert_eq!(ring.pop_into(&mut read_a), 10_000);
        assert_eq!(read_a, chunk_a);
        assert_eq!(ring.available(), 0);

        // Concurrent SPSC transfer of 100,000 stereo frames across wraparound boundaries
        let total_frames = 100_000usize;
        let producer_ring = ring.clone();
        let prod = thread::spawn(move || {
            let mut sent = 0usize;
            let mut buf = [0i16; 480 * 2];
            while sent < total_frames {
                let n = 480.min(total_frames - sent);
                for i in 0..n {
                    let seq = ((sent + i) % 30_000) as i16;
                    buf[i * 2] = seq;
                    buf[i * 2 + 1] = -seq;
                }
                let pushed = producer_ring.push_slice(&buf[..n * 2]);
                if pushed == 0 {
                    thread::yield_now();
                } else {
                    sent += pushed / 2;
                }
            }
        });

        let mut got_frames = 0usize;
        let mut dst = [0i16; 256 * 2];
        while got_frames < total_frames {
            let popped = ring.pop_into(&mut dst);
            if popped == 0 {
                thread::yield_now();
                continue;
            }
            for i in 0..(popped / 2) {
                let exp = ((got_frames + i) % 30_000) as i16;
                assert_eq!(dst[i * 2], exp);
                assert_eq!(dst[i * 2 + 1], -exp);
            }
            got_frames += popped / 2;
        }
        prod.join().unwrap();
        assert_eq!(got_frames, total_frames);
    }

    #[test]
    fn rational_aac_pts_zero_drift_over_one_hour() {
        // 1 hour @ 48 kHz = 172,800,000 samples = 168,750 AAC-LC frames (1024 samples each)
        let frames_1hr: u64 = 168_750;
        let (end_pts, _) = rational_aac_packet_timing(0, frames_1hr);
        let expected_1hr: i64 = 36_000_000_000; // exact 3600.0000000s in 100ns ticks
        assert_eq!(
            end_pts, expected_1hr,
            "Rational AAC PTS must have ZERO drift after 1 hour (got {} vs {})",
            end_pts, expected_1hr
        );
        // Confirm old fixed 213_333 tick duration would drift by 5.625ms (56,250 ticks)
        assert_eq!(expected_1hr - (frames_1hr as i64 * 213_333), 56_250);
    }

    #[test]
    fn adaptive_drift_eliminates_periodic_silence_dropouts_on_slow_and_fast_dacs() {
        // 1. Slow DAC (-1000 ppm: 47,952 Hz vs 48,000 Hz QPC clock) over 700 chunks (~30s).
        let q = Arc::new(SpscAudioRing::new());
        let mut st = AudioPopState::new();
        let mut out = vec![0i16; CHUNK_SAMPLES];
        let mut scratch = vec![0i16; (CHUNK_FRAMES + 8) * 2];

        let mut phase = 0.0f64;
        let mut push_buf = Vec::<i16>::with_capacity(CHUNK_SAMPLES * 2);
        let mut push_sine = |ring: &SpscAudioRing, frames: usize| {
            push_buf.clear();
            for _ in 0..frames {
                let s = ((phase * std::f64::consts::TAU).sin() * 18000.0) as i16;
                phase += 440.0 / 48_000.0;
                push_buf.push(s);
                push_buf.push(s);
            }
            let written = ring.push_slice(&push_buf);
            assert_eq!(written, push_buf.len(), "SPSC ring should never overflow in slow DAC test");
        };
        push_sine(&q, CHUNK_FRAMES + TARGET_BUFFER_FRAMES + 256);

        let mut frac_acc = 0.0f64;
        let mut silent_chunks = 0usize;
        let mut min_q_frames = usize::MAX;
        for _ in 0..700 {
            let pk = pop_chunk_i16_direct(&q, &mut out, &mut scratch, true, &mut st);
            assert!(st.primed, "slow DAC drift must never drop out of primed state");
            if pk.0 < 0.1 {
                silent_chunks += 1;
            }
            frac_acc += CHUNK_FRAMES as f64 * 0.999;
            let feed = frac_acc.floor() as usize;
            frac_acc -= feed as f64;
            push_sine(&q, feed);
            min_q_frames = min_q_frames.min(q.available() / 2);
        }
        assert_eq!(silent_chunks, 0, "Expected ZERO silent dropout chunks under -1000ppm drift");
        assert!(min_q_frames > 240, "Queue should maintain healthy cushion, min={}", min_q_frames);

        // 2. Fast DAC (+1000 ppm: 48,048 Hz) over 700 chunks (~30s): must never hit SPSC_CAP
        let q_fast = Arc::new(SpscAudioRing::new());
        let mut st_fast = AudioPopState::new();
        let init_fast = vec![12000i16; (CHUNK_FRAMES + TARGET_BUFFER_FRAMES) * 2];
        q_fast.push_slice(&init_fast);
        let mut frac_fast = 0.0f64;
        let mut max_q_samples = 0usize;
        let ones = vec![12000i16; (CHUNK_FRAMES + 512) * 2];
        for _ in 0..700 {
            let _ = pop_chunk_i16_direct(&q_fast, &mut out, &mut scratch, false, &mut st_fast);
            frac_fast += CHUNK_FRAMES as f64 * 1.001;
            let feed = frac_fast.floor() as usize;
            frac_fast -= feed as f64;
            q_fast.push_slice(&ones[..feed * 2]);
            max_q_samples = max_q_samples.max(q_fast.available());
        }
        assert!(
            max_q_samples < SPSC_CAP - 1024,
            "Fast DAC (+1000ppm) should stay well below overflow cap, peaked at {}",
            max_q_samples
        );

        // 3. Sustained ±10ms sawtooth jitter centered at 40ms must keep adj == 0 (zero pitch wobble!)
        let q_saw = Arc::new(SpscAudioRing::new());
        let mut st_saw = AudioPopState::new();
        let init_saw = vec![10000i16; (CHUNK_FRAMES + TARGET_BUFFER_FRAMES) * 2];
        q_saw.push_slice(&init_saw);
        for tick in 0..240usize {
            let _ = pop_chunk_i16_direct(&q_saw, &mut out, &mut scratch, false, &mut st_saw);
            assert_eq!(
                st_saw.last_adj, 0,
                "Normal ±10ms jitter around 40ms must stay in deadband (adj=0) at tick {}",
                tick
            );
            let jitter_feed = if tick % 2 == 0 {
                CHUNK_FRAMES - 480
            } else {
                CHUNK_FRAMES + 480
            };
            q_saw.push_slice(&ones[..jitter_feed * 2]);
        }

        // 4. Single transient partial underrun must NOT cause a 42.67ms dead-silence next chunk!
        let q_jit = Arc::new(SpscAudioRing::new());
        let mut st_jit = AudioPopState::new();
        let init_jit = vec![15000i16; (CHUNK_FRAMES + TARGET_BUFFER_FRAMES) * 2];
        q_jit.push_slice(&init_jit);
        let _ = pop_chunk_i16_direct(&q_jit, &mut out, &mut scratch, true, &mut st_jit);
        assert!(st_jit.primed);
        q_jit.clear_consumer();
        q_jit.push_slice(&vec![15000i16; 1900 * 2]);
        let pk_partial = pop_chunk_i16_direct(&q_jit, &mut out, &mut scratch, true, &mut st_jit);
        assert!(pk_partial.0 > 0.3);
        assert!(st_jit.primed, "Single partial underrun must NOT drop primed flag!");
        q_jit.push_slice(&vec![15000i16; CHUNK_FRAMES * 2]);
        let pk_next = pop_chunk_i16_direct(&q_jit, &mut out, &mut scratch, true, &mut st_jit);
        assert!(
            pk_next.0 > 0.3,
            "Next chunk after transient underrun must NOT be silenced (got peak {})",
            pk_next.0
        );

        // 5. Tiny shortfall (<= 12 frames = 0.25ms): stretches seamlessly with ZERO trailing silence
        q_jit.clear_consumer();
        q_jit.push_slice(&vec![14000i16; (CHUNK_FRAMES - 8) * 2]);
        let _ = pop_chunk_i16_direct(&q_jit, &mut out, &mut scratch, true, &mut st_jit);
        assert!(
            out[out.len() - 2].abs() > 10_000,
            "Tiny 8-frame shortfall must stretch seamlessly without fading tail to zero (tail={})",
            out[out.len() - 2]
        );

        // 6. Complete silence (0 frames) unprimes cleanly so a 480-frame sound onset does NOT chop
        q_jit.clear_consumer();
        let pk_empty = pop_chunk_i16_direct(&q_jit, &mut out, &mut scratch, true, &mut st_jit);
        assert_eq!(pk_empty.0, 0.0);
        assert!(!st_jit.primed, "Completely empty queue must enter clean re-prime wait");
        q_jit.push_slice(&vec![16000i16; 480 * 2]);
        let pk_onset_wait = pop_chunk_i16_direct(&q_jit, &mut out, &mut scratch, true, &mut st_jit);
        assert_eq!(
            pk_onset_wait.0, 0.0,
            "480-frame onset after silence should wait for re-prime cushion instead of chopping!"
        );
        assert_eq!(
            q_jit.available(),
            480 * 2,
            "480 onset frames must remain intact in queue for smooth unchopped playback"
        );
    }

    #[test]
    fn aac_pts_clock_reanchors_on_discontinuity_and_zero_offset_tick_target() {
        // 1. Verify tick 0 wake target includes TARGET_BUFFER_FRAMES so a live 48kHz stream primes
        //    immediately on tick 0 with 0.0ms A/V offset both at startup (base=0) AND after a
        //    non-grid resume/clock-jump (e.g. active_now_ns = 10.000s, where 10s % 42.667ms = 16ms).
        for &base_ns in &[0u64, 10_000_000_000u64, 10_025_000_000u64] {
            let wake0_ns = audio_tick_target_ns(base_ns, 0);
            let wait_ns = wake0_ns - base_ns;
            let produced_frames_at_wake0 =
                ((wait_ns as u128 * AUDIO_SAMPLE_RATE as u128) / 1_000_000_000u128) as usize;
            assert_eq!(produced_frames_at_wake0, CHUNK_FRAMES + TARGET_BUFFER_FRAMES);
            let mut st = AudioPopState::new();
            let consume = st.plan_consume_frames(produced_frames_at_wake0 * 2, CHUNK_FRAMES);
            assert_eq!(
                consume,
                Some(CHUNK_FRAMES),
                "Live 48kHz stream at base_ns={} must prime on tick 0 with zero initial silence offset",
                base_ns
            );
            let (pts0, dur0) = audio_tick_pts_and_dur_100ns(base_ns, 0);
            assert_eq!(pts0, (base_ns / 100) as i64, "Tick 0 PTS must anchor exactly at base_ns");
            assert_eq!(dur0, 426_666);
        }

        // 2. Verify AacPtsClock stays drift-free on normal ticks and re-anchors cleanly on both
        //    forward and backward >250ms jumps.
        let mut clk = AacPtsClock::default();
        let chunk_dur = ((CHUNK_FRAMES as u128 * 10_000_000) / AUDIO_SAMPLE_RATE as u128) as i64;
        assert!(!clk.note_input(0, chunk_dur));
        let (p0, _) = clk.next_packet_timing(0);
        let (p1, _) = clk.next_packet_timing(0);
        assert_eq!(p0, 0);
        assert_eq!(p1, 213_333);

        // Normal consecutive chunk: no discontinuity jump
        assert!(!clk.note_input(chunk_dur, chunk_dur));
        let (p2, _) = clk.next_packet_timing(chunk_dur);
        assert_eq!(p2, 426_666);

        // Forward +2.0s stall jump -> must re-anchor immediately
        let jump_pts = 20_000_000i64;
        assert!(clk.note_input(jump_pts, chunk_dur));
        let (pj, _) = clk.next_packet_timing(jump_pts);
        assert_eq!(pj, jump_pts, "AAC PTS must re-anchor to post-jump timeline");

        // Backward -1.0s jump -> must also re-anchor immediately
        let back_pts = 10_000_000i64;
        assert!(clk.note_input(back_pts, chunk_dur));
        let (pb, _) = clk.next_packet_timing(back_pts);
        assert_eq!(pb, back_pts, "AAC PTS must re-anchor on backward jump");

        // 3. Exercise SpscAudioRing::push_zeros across wraparound boundary
        let ring = SpscAudioRing::new();
        let fill = vec![7i16; SPSC_CAP - 1024];
        assert_eq!(ring.push_slice(&fill), SPSC_CAP - 1024);
        let mut sink = vec![0i16; SPSC_CAP - 1024];
        assert_eq!(ring.pop_into(&mut sink), SPSC_CAP - 1024);
        assert_eq!(ring.push_zeros(2048), 2048);
        let mut z = vec![99i16; 2048];
        assert_eq!(ring.pop_into(&mut z), 2048);
        assert!(z.iter().all(|&v| v == 0), "Wrapped push_zeros must produce exact zeros");
    }

    #[test]
    fn rnnoise_stereo_processor_preserves_length_attenuates_noise_and_handles_nan() {
        // 1. Mono fast path (L == R): runs single RNN, keeps exact L == R parity, attenuates noise
        let mut rn_mono = RnnoiseStereoProcessor::new();
        let mut seed: u32 = 0x1234_5678;
        let mut mono_in_e = 0.0f64;
        let mut mono_out_e = 0.0f64;
        for chunk_i in 0..24 {
            let mut buf = vec![0.0f32; CHUNK_SAMPLES];
            for pair in buf.as_chunks_mut::<2>().0 {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let u = (((seed >> 8) as f32 / 16_777_216.0) * 2.0 - 1.0) * 0.03;
                pair[0] = u;
                pair[1] = u;
            }
            let in_e: f64 = buf.iter().map(|&v| (v as f64) * (v as f64)).sum();
            rn_mono.process_stereo_interleaved(&mut buf);
            assert!(!rn_mono.stereo_active, "Identical L/R must stay on mono fast path");
            for pair in buf.as_chunks::<2>().0 {
                assert_eq!(pair[0], pair[1], "Mono fast path must mirror L == R exactly");
            }
            let out_e: f64 = buf.iter().map(|&v| (v as f64) * (v as f64)).sum();
            if chunk_i >= 16 {
                mono_in_e += in_e;
                mono_out_e += out_e;
            }
        }
        assert!(
            mono_out_e < mono_in_e * 0.40,
            "Mono RNNoise should strongly attenuate steady broadband noise: in={} out={}",
            mono_in_e,
            mono_out_e
        );

        // 2. True stereo transition (L != R) + NaN / Inf resilience
        let mut rn = RnnoiseStereoProcessor::new();
        let mut tail_rms_in = 0.0f64;
        let mut tail_rms_out = 0.0f64;
        for chunk_i in 0..24 {
            let mut buf = vec![0.0f32; CHUNK_SAMPLES];
            for s in buf.iter_mut() {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let u = ((seed >> 8) as f32 / 16_777_216.0) * 2.0 - 1.0;
                *s = u * 0.03;
            }
            let in_e: f64 = buf.iter().map(|&v| (v as f64) * (v as f64)).sum();
            rn.process_stereo_interleaved(&mut buf);
            assert!(rn.stereo_active, "Distinct L/R must engage dual-channel stereo mode");
            let out_e: f64 = buf.iter().map(|&v| (v as f64) * (v as f64)).sum();
            assert!(buf.iter().all(|v| v.is_finite()), "RNNoise output must be finite");
            if chunk_i >= 16 {
                tail_rms_in += in_e;
                tail_rms_out += out_e;
            }
        }
        assert!(
            tail_rms_out < tail_rms_in * 0.40,
            "Stereo RNNoise should strongly attenuate steady broadband noise (>60% energy reduction): in={} out={}",
            tail_rms_in,
            tail_rms_out
        );

        // NaN / Inf resilience
        let mut bad = vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.5, -0.5, 0.0];
        rn.process_stereo_interleaved(&mut bad);
        assert!(bad.iter().all(|v| v.is_finite()));
        rn.reset();
        assert!(!rn.stereo_active);
    }

    #[test]
    fn process_loopback_propvariant_layout_and_handleless_pid_lookup() {
        // Verify RawPropVariantBlob fits cleanly inside PROPVARIANT on both x64 and x86
        assert!(std::mem::size_of::<RawPropVariantBlob>() <= std::mem::size_of::<PROPVARIANT>());
        assert!(std::mem::align_of::<RawPropVariantBlob>() <= std::mem::align_of::<PROPVARIANT>());
        // Handle-less Toolhelp32 lookup should find common Windows processes (e.g. csrss/svchost/explorer)
        // and never return None for empty or crash on nonexistent process
        assert!(find_process_pid_by_exe_stem("").is_none());
        assert!(find_process_pid_by_exe_stem("___definitely_not_running_replayrs_xyz___").is_none());
        assert!(
            find_process_pid_by_exe_stem("svchost.exe").is_some()
                || find_process_pid_by_exe_stem("explorer").is_some(),
            "Toolhelp32 should locate standard Windows system process without OpenProcess"
        );

        // Multi-root Electron process tree: stray crashpad helper (PID 100) vs real root (PID 200 w/ 3 children)
        let electron_tree = vec![
            (100, 1),   // singleton helper
            (200, 1),   // real root
            (201, 200), // renderer
            (202, 200), // GPU
            (203, 200), // audio service
        ];
        assert_eq!(
            select_root_process_pid(&electron_tree),
            Some(200),
            "Must select the root with the largest matching descendant subtree"
        );

        // Fallback anti-thrash guard: when Process Loopback failed for PID 500 and fell back to
        // system loopback (active=None), 1 Hz poll must NOT break and reconnect every second!
        assert!(!should_switch_process_loopback(Some(500), None, Some(500)));
        // When failed PID restarts with a new PID 600, it must retry cleanly
        assert!(should_switch_process_loopback(Some(600), None, Some(500)));
        // Normal transitions: None -> Some(200) or Some(200) -> None must switch
        assert!(should_switch_process_loopback(Some(200), None, None));
        assert!(should_switch_process_loopback(None, Some(200), None));
        assert!(!should_switch_process_loopback(Some(200), Some(200), None));
    }
}
