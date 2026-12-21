use crate::config::{AppConfig, AudioTrackMode};
use crate::diag;
use crate::ring_buffer::{EncodedAudioPacket, ReplayRingBuffer};
use crate::telemetry::SharedTelemetry;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::{implement, GUID, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, EDataFlow, ERole, IAudioCaptureClient, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE,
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
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateWaitableTimerExW, SetEvent, SetWaitableTimer, WaitForMultipleObjects,
    WaitForSingleObject, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
};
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
/// Lock-free power-of-two SPSC audio sample ring capacity (16,384 stereo frames = 341.3ms @ 48kHz).
const SPSC_CAP: usize = 32_768;
const SPSC_MASK: usize = SPSC_CAP - 1;

#[repr(align(64))]
struct CachePaddedAtomic(AtomicUsize);

/// Zero-dependency, cache-line-aligned lock-free Single-Producer Single-Consumer ring buffer
/// for interleaved stereo `i16` PCM samples (eliminates mutex contention between WASAPI and AAC threads).
/// Uses a raw heap allocation (`NonNull<i16>`) so producer and consumer never form overlapping
/// `&[i16]` / `&mut [i16]` slice references across the shared ring buffer.
struct SpscAudioRing {
    head: CachePaddedAtomic,
    tail: CachePaddedAtomic,
    ptr: NonNull<i16>,
}

unsafe impl Send for SpscAudioRing {}
unsafe impl Sync for SpscAudioRing {}

impl Drop for SpscAudioRing {
    fn drop(&mut self) {
        unsafe {
            let slice_ptr = std::ptr::slice_from_raw_parts_mut(self.ptr.as_ptr(), SPSC_CAP);
            drop(Box::from_raw(slice_ptr));
        }
    }
}

impl SpscAudioRing {
    fn new() -> Self {
        let boxed = vec![0i16; SPSC_CAP].into_boxed_slice();
        let raw = Box::into_raw(boxed) as *mut i16;
        let ptr = NonNull::new(raw).expect("non-null SPSC audio ring allocation");
        Self {
            head: CachePaddedAtomic(AtomicUsize::new(0)),
            tail: CachePaddedAtomic(AtomicUsize::new(0)),
            ptr,
        }
    }

    #[inline]
    fn available(&self) -> usize {
        let t = self.tail.0.load(Ordering::Acquire);
        let h = self.head.0.load(Ordering::Relaxed);
        t.wrapping_sub(h)
    }

    /// Producer-only: push as many even stereo-aligned samples from `src` as fit without blocking.
    #[inline]
    fn push_slice(&self, src: &[i16]) -> usize {
        let even_len = src.len() & !1;
        if even_len == 0 {
            return 0;
        }
        let t = self.tail.0.load(Ordering::Relaxed);
        let h = self.head.0.load(Ordering::Acquire);
        let free = (SPSC_CAP.saturating_sub(t.wrapping_sub(h))) & !1;
        let to_write = even_len.min(free);
        if to_write == 0 {
            return 0;
        }
        let idx = t & SPSC_MASK;
        let first = (SPSC_CAP - idx).min(to_write);
        let second = to_write - first;
        unsafe {
            let base = self.ptr.as_ptr();
            std::ptr::copy_nonoverlapping(src.as_ptr(), base.add(idx), first);
            if second > 0 {
                std::ptr::copy_nonoverlapping(src.as_ptr().add(first), base, second);
            }
        }
        self.tail.0.store(t.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// Producer-only: push `count` (rounded down to stereo pair) silent zero samples without blocking.
    #[inline]
    fn push_zeros(&self, count: usize) -> usize {
        let even_len = count & !1;
        if even_len == 0 {
            return 0;
        }
        let t = self.tail.0.load(Ordering::Relaxed);
        let h = self.head.0.load(Ordering::Acquire);
        let free = (SPSC_CAP.saturating_sub(t.wrapping_sub(h))) & !1;
        let to_write = even_len.min(free);
        if to_write == 0 {
            return 0;
        }
        let idx = t & SPSC_MASK;
        let first = (SPSC_CAP - idx).min(to_write);
        let second = to_write - first;
        unsafe {
            let base = self.ptr.as_ptr();
            std::ptr::write_bytes(base.add(idx), 0, first);
            if second > 0 {
                std::ptr::write_bytes(base, 0, second);
            }
        }
        self.tail.0.store(t.wrapping_add(to_write), Ordering::Release);
        to_write
    }

    /// Consumer-only: pop up to `dst.len()` (stereo-even) samples into `dst`.
    #[inline]
    fn pop_into(&self, dst: &mut [i16]) -> usize {
        let want = dst.len() & !1;
        if want == 0 {
            return 0;
        }
        let h = self.head.0.load(Ordering::Relaxed);
        let t = self.tail.0.load(Ordering::Acquire);
        let avail = t.wrapping_sub(h) & !1;
        let to_read = want.min(avail);
        if to_read == 0 {
            return 0;
        }
        let idx = h & SPSC_MASK;
        let first = (SPSC_CAP - idx).min(to_read);
        let second = to_read - first;
        unsafe {
            let base = self.ptr.as_ptr() as *const i16;
            std::ptr::copy_nonoverlapping(base.add(idx), dst.as_mut_ptr(), first);
            if second > 0 {
                std::ptr::copy_nonoverlapping(base, dst.as_mut_ptr().add(first), second);
            }
        }
        self.head.0.store(h.wrapping_add(to_read), Ordering::Release);
        to_read
    }

    /// Consumer-only: discard all buffered samples cleanly (safe against concurrent producer).
    #[inline]
    fn clear_consumer(&self) {
        let t = self.tail.0.load(Ordering::Acquire);
        self.head.0.store(t, Ordering::Release);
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
        let dev_id = unsafe { pwstrdeviceid.to_string().unwrap_or_default() };
        if self.affects_active_endpoint(&dev_id) {
            self.signal_reopen();
        }
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        let dev_id = unsafe { pwstrdeviceid.to_string().unwrap_or_default() };
        if self.affects_active_endpoint(&dev_id) {
            self.signal_reopen();
        }
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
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
            let shared_c = shared.clone();
            handles.push(
                thread::Builder::new()
                    .name("wasapi_loopback".to_string())
                    .spawn(move || {
                        run_wasapi_capture(true, &dev_id, buf_c, paused_c, stop_c, shared_c);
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
                        run_wasapi_capture(false, &dev_id, buf_c, paused_c, stop_c, shared_c);
                    })
                    .map_err(|e| format!("spawn mic: {}", e))?,
            );
        }

        let stop_enc = stop_flag.clone();
        let cap_sys = cfg.capture_system_audio;
        let cap_mic = cfg.capture_mic_audio;
        let sys_vol = cfg.system_audio_volume;
        let mic_vol = cfg.mic_audio_volume;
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

fn run_wasapi_capture(
    is_loopback: bool,
    device_id: &str,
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

        while !stop.load(Ordering::Relaxed) {
            resampler_state.reset();
            reopen_local.store(false, Ordering::SeqCst);
            if is_loopback {
                shared.reopen_sys.store(false, Ordering::SeqCst);
            } else {
                shared.reopen_mic.store(false, Ordering::SeqCst);
            }

            let Ok((device, actual_dev_id, friendly_name)) =
                open_mm_device(enumerator.as_ref(), is_loopback, device_id)
            else {
                if let Ok(mut cur) = opened_device_id.lock() {
                    cur.clear();
                }
                set_device_name(&shared, is_loopback, String::new());
                let _ = WaitForSingleObject(wake_event, 500);
                continue;
            };

            let wfx = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: AUDIO_CHANNELS,
                nSamplesPerSec: AUDIO_SAMPLE_RATE,
                nAvgBytesPerSec: AUDIO_SAMPLE_RATE * (AUDIO_CHANNELS as u32) * 2,
                nBlockAlign: AUDIO_CHANNELS * 2,
                wBitsPerSample: 16,
                cbSize: 0,
            };

            let loopback_flag = if is_loopback {
                AUDCLNT_STREAMFLAGS_LOOPBACK
            } else {
                0
            };
            let autoconv_flags = loopback_flag
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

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

            while !stop.load(Ordering::Relaxed) {
                let ext_reopen = if is_loopback {
                    shared.reopen_sys.swap(false, Ordering::SeqCst)
                } else {
                    shared.reopen_mic.swap(false, Ordering::SeqCst)
                };
                if reopen_local.swap(false, Ordering::SeqCst) || ext_reopen {
                    diag::log_info(
                        tag,
                        "Audio endpoint change / redetect detected; reopening stream",
                    );
                    break;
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
        out_packets: &mut Vec<EncodedAudioPacket>,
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
                                    let bytes: Arc<[u8]> =
                                        Arc::from(std::slice::from_raw_parts(p, clen as usize));
                                    let (out_pts, out_dur) =
                                        self.pts_clock.next_packet_timing(pts_100ns);
                                    out_packets.push(EncodedAudioPacket {
                                        data: bytes,
                                        pts_100ns: out_pts,
                                        duration_100ns: out_dur,
                                    });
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

#[allow(clippy::too_many_arguments)]
fn run_audio_clock_and_encode(
    epoch: Instant,
    paused_accum_ns: Arc<AtomicU64>,
    resume_gen: Arc<AtomicU32>,
    cap_sys: bool,
    cap_mic: bool,
    sys_vol: f32,
    mic_vol: f32,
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
        let mut enc2 = if separate {
            match AacEncoder::new(bitrate_bps) {
                Ok(e) => Some(e),
                Err(err) => {
                    diag::log_warn(
                        "aac_enc",
                        &format!("Second AAC encoder failed (falling back to 1 track): {}", err),
                    );
                    separate = false;
                    if let Ok(mut rb) = ring.lock() {
                        rb.meta.audio_tracks = 1;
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

        let sys_unity = (sys_vol - 1.0).abs() < 1e-4;
        let mic_unity = (mic_vol - 1.0).abs() < 1e-4;
        let need_f32_sys = cap_sys && (!sys_unity || (cap_mic && !separate));
        let need_f32_mic = cap_mic && (!mic_unity || (cap_sys && !separate));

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
        let mut pcm_out2 = if separate {
            vec![0i16; CHUNK_SAMPLES]
        } else {
            Vec::new()
        };
        let mut pkts1: Vec<EncodedAudioPacket> = Vec::with_capacity(4);
        let mut pkts2: Vec<EncodedAudioPacket> = Vec::with_capacity(4);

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
                seen_resume_gen = cur_resume_gen;
                sys_buf.clear_consumer();
                mic_buf.clear_consumer();
                enc1.flush();
                if let Some(ref mut e2) = enc2 {
                    e2.flush();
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
                sys_buf.clear_consumer();
                mic_buf.clear_consumer();
                enc1.flush();
                if let Some(ref mut e2) = enc2 {
                    e2.flush();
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

            if separate {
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
                let ml_mr = if mic_unity {
                    pop_chunk_i16_direct(
                        &mic_buf,
                        &mut pcm_out2,
                        &mut scratch_i16,
                        meter_on,
                        &mut mic_state,
                    )
                } else {
                    let pk = pop_chunk_f32(
                        &mic_buf,
                        &mut mic_f32,
                        &mut tmp_f32_i16,
                        &mut scratch_i16,
                        mic_vol,
                        meter_on,
                        &mut mic_state,
                    );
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
                        for pkt in pkts1.drain(..) {
                            rb.push_audio(0, pkt);
                        }
                        for pkt in pkts2.drain(..) {
                            rb.push_audio(1, pkt);
                        }
                    }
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
                        let pk = if mic_unity {
                            pop_chunk_i16_direct(
                                &mic_buf,
                                &mut pcm_out1,
                                &mut scratch_i16,
                                meter_on,
                                &mut mic_state,
                            )
                        } else {
                            let p = pop_chunk_f32(
                                &mic_buf,
                                &mut mic_f32,
                                &mut tmp_f32_i16,
                                &mut scratch_i16,
                                mic_vol,
                                meter_on,
                                &mut mic_state,
                            );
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
                        let ml_mr = pop_chunk_f32(
                            &mic_buf,
                            &mut mic_f32,
                            &mut tmp_f32_i16,
                            &mut scratch_i16,
                            mic_vol,
                            meter_on,
                            &mut mic_state,
                        );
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
                        for pkt in pkts1.drain(..) {
                            rb.push_audio(0, pkt);
                        }
                    }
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

    let mut peak_l = 0.0f32;
    let mut peak_r = 0.0f32;
    for pair in out.chunks_exact(2) {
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
}
