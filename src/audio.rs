use crate::config::{AppConfig, AudioTrackMode};
use crate::diag;
use crate::ring_buffer::{EncodedAudioPacket, ReplayRingBuffer};
use crate::telemetry::SharedTelemetry;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::{implement, GUID, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, EDataFlow, ERole, IAudioCaptureClient, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    WAVE_FORMAT_PCM,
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
// Even stereo-aligned 280ms queue cap
const MAX_QUEUE_SAMPLES: usize =
    ((AUDIO_SAMPLE_RATE as usize) * 280 / 1000) * (AUDIO_CHANNELS as usize);

/// Shared audio runtime state exposed to Engine / Telemetry / UI
pub struct AudioSharedState {
    pub sys_device_name: Mutex<String>,
    pub mic_device_name: Mutex<String>,
    pub switch_count: AtomicU32,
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

        let sys_buf = Arc::new(Mutex::new(VecDeque::<i16>::with_capacity(
            if cfg.capture_system_audio {
                MAX_QUEUE_SAMPLES
            } else {
                0
            },
        )));
        let mic_buf = Arc::new(Mutex::new(VecDeque::<i16>::with_capacity(
            if cfg.capture_mic_audio {
                MAX_QUEUE_SAMPLES
            } else {
                0
            },
        )));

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
    queue: Arc<Mutex<VecDeque<i16>>>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    shared: Arc<AudioSharedState>,
) {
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
                        let is_silent = (buf_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0
                            || data_ptr.is_null();

                        if active_fmt.passthrough_48k_s16_stereo {
                            let sample_count = (num_frames as usize) * (AUDIO_CHANNELS as usize);
                            if let Ok(mut q) = queue.lock() {
                                if is_silent {
                                    let new_len = q.len() + sample_count;
                                    q.resize(new_len, 0);
                                } else {
                                    let slice = std::slice::from_raw_parts(
                                        data_ptr as *const i16,
                                        sample_count,
                                    );
                                    q.extend(slice.iter().copied());
                                }
                                trim_audio_deque(&mut q);
                            }
                        } else {
                            // Native format fallback: phase-continuous downmix/resample to 48kHz stereo i16
                            if is_silent {
                                let out_frames =
                                    resampler_state.advance_silent(num_frames as usize, active_fmt);
                                if out_frames > 0 {
                                    if let Ok(mut q) = queue.lock() {
                                        let new_len = q.len() + out_frames * 2;
                                        q.resize(new_len, 0);
                                        trim_audio_deque(&mut q);
                                    }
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
                                if let Ok(mut q) = queue.lock() {
                                    q.extend(resample_scratch.iter().copied());
                                    trim_audio_deque(&mut q);
                                }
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

#[inline]
fn trim_audio_deque(q: &mut VecDeque<i16>) {
    if q.len() > MAX_QUEUE_SAMPLES {
        let excess = q.len() - MAX_QUEUE_SAMPLES;
        let drop_even = ((excess + 1) & !1).min(q.len() & !1);
        q.drain(..drop_even);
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

struct AacEncoder {
    mft: IMFTransform,
    in_sample: windows::Win32::Media::MediaFoundation::IMFSample,
    in_buf: windows::Win32::Media::MediaFoundation::IMFMediaBuffer,
    out_sample: Option<windows::Win32::Media::MediaFoundation::IMFSample>,
    provides_samples: bool,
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
            user_data,
        })
    }

    unsafe fn flush(&self) {
        let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    }

    unsafe fn encode_pcm_into(
        &self,
        pcm: &[i16],
        pts_100ns: i64,
        dur_100ns: i64,
        out_packets: &mut Vec<EncodedAudioPacket>,
    ) {
        out_packets.clear();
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
                                    let out_pts = s.GetSampleTime().unwrap_or(pts_100ns);
                                    let out_dur = s.GetSampleDuration().unwrap_or(213_333);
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
    sys_buf: Arc<Mutex<VecDeque<i16>>>,
    mic_buf: Arc<Mutex<VecDeque<i16>>>,
    ring: Arc<Mutex<ReplayRingBuffer>>,
    last_error: Arc<Mutex<Option<String>>>,
    telemetry: Option<Arc<SharedTelemetry>>,
    paused: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    aac_ready_tx: std::sync::mpsc::Sender<()>,
) {
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();

        let mut separate = cap_sys && cap_mic && track_mode == AudioTrackMode::SeparateTwoTracks;
        let enc1 = match AacEncoder::new(bitrate_bps) {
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
        let enc2 = if separate {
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

        // Drift-free rational sample clock (2048 frames @ 48kHz = 42.666...ms)
        let sr = AUDIO_SAMPLE_RATE as u64;
        let cf = CHUNK_FRAMES as u64;
        let chunk_dur_100ns: i64 = (cf * 10_000_000 / sr) as i64;
        let mut tick_idx: u64 = 0;
        let mut was_paused = paused.load(Ordering::Relaxed);
        let mut seen_resume_gen = resume_gen.load(Ordering::Acquire);
        let mut meter_on = false;
        let mut sys_primed = false;
        let mut mic_primed = false;

        while !stop.load(Ordering::Relaxed) {
            let cur_resume_gen = resume_gen.load(Ordering::Acquire);
            if paused.load(Ordering::Relaxed) {
                if !was_paused {
                    was_paused = true;
                    sys_primed = false;
                    mic_primed = false;
                    if let Ok(mut q) = sys_buf.lock() {
                        q.clear();
                    }
                    if let Ok(mut q) = mic_buf.lock() {
                        q.clear();
                    }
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
                sys_primed = false;
                mic_primed = false;
                seen_resume_gen = cur_resume_gen;
                if let Ok(mut q) = sys_buf.lock() {
                    q.clear();
                }
                if let Ok(mut q) = mic_buf.lock() {
                    q.clear();
                }
                enc1.flush();
                if let Some(ref e2) = enc2 {
                    e2.flush();
                }
                let p_ns = paused_accum_ns.load(Ordering::Acquire);
                let active_ns = (Instant::now().duration_since(epoch).as_nanos() as u64)
                    .saturating_sub(p_ns);
                tick_idx = ((active_ns as u128 * sr as u128) / (1_000_000_000u128 * cf as u128)) as u64;
            }

            let p_ns = paused_accum_ns.load(Ordering::Acquire);
            let target_ns = (((tick_idx + 1) as u128 * cf as u128 * 1_000_000_000u128) / sr as u128) as u64;
            let active_now_ns = (Instant::now().duration_since(epoch).as_nanos() as u64)
                .saturating_sub(p_ns);

            if target_ns > active_now_ns + 250_000_000 {
                tick_idx = ((active_now_ns as u128 * sr as u128) / (1_000_000_000u128 * cf as u128)) as u64;
            } else if target_ns > active_now_ns {
                let wait_ns = (target_ns - active_now_ns).min(120_000_000);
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
            } else if active_now_ns - target_ns > 250_000_000 {
                tick_idx = ((active_now_ns as u128 * sr as u128) / (1_000_000_000u128 * cf as u128)) as u64;
            }

            if stop.load(Ordering::Relaxed) || paused.load(Ordering::Relaxed) {
                continue;
            }

            let pts_100ns = ((tick_idx as u128 * cf as u128 * 10_000_000u128) / sr as u128) as i64;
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
                    pop_chunk_i16_direct(&sys_buf, &mut pcm_out1, meter_on, &mut sys_primed)
                } else {
                    let pk = pop_chunk_f32(&sys_buf, &mut sys_f32, sys_vol, meter_on, &mut sys_primed);
                    f32_to_i16_single_clip(&sys_f32, &mut pcm_out1);
                    pk
                };
                let ml_mr = if mic_unity {
                    pop_chunk_i16_direct(&mic_buf, &mut pcm_out2, meter_on, &mut mic_primed)
                } else {
                    let pk = pop_chunk_f32(&mic_buf, &mut mic_f32, mic_vol, meter_on, &mut mic_primed);
                    f32_to_i16_single_clip(&mic_f32, &mut pcm_out2);
                    pk
                };
                sys_l = sl_sr.0;
                sys_r = sl_sr.1;
                mic_l = ml_mr.0;
                mic_r = ml_mr.1;

                enc1.encode_pcm_into(&pcm_out1, pts_100ns, chunk_dur_100ns, &mut pkts1);
                if let Some(ref e2) = enc2 {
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
                            pop_chunk_i16_direct(&sys_buf, &mut pcm_out1, meter_on, &mut sys_primed)
                        } else {
                            let p = pop_chunk_f32(&sys_buf, &mut sys_f32, sys_vol, meter_on, &mut sys_primed);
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
                            pop_chunk_i16_direct(&mic_buf, &mut pcm_out1, meter_on, &mut mic_primed)
                        } else {
                            let p = pop_chunk_f32(&mic_buf, &mut mic_f32, mic_vol, meter_on, &mut mic_primed);
                            f32_to_i16_single_clip(&mic_f32, &mut pcm_out1);
                            p
                        };
                        sys_l = 0.0;
                        sys_r = 0.0;
                        mic_l = pk.0;
                        mic_r = pk.1;
                    }
                    (true, true) => {
                        let sl_sr = pop_chunk_f32(&sys_buf, &mut sys_f32, sys_vol, meter_on, &mut sys_primed);
                        let ml_mr = pop_chunk_f32(&mic_buf, &mut mic_f32, mic_vol, meter_on, &mut mic_primed);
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

// 20ms stereo pre-buffer cushion (960 frames * 2ch) absorbs 10ms WASAPI packet cadence vs 42.67ms AAC chunks
// without periodic 2.67ms hard zero-fill underrun clicks.
const PREBUF_CUSHION_SAMPLES: usize = 960 * (AUDIO_CHANNELS as usize);

/// Zero-float bulk slice copy from `VecDeque<i16>` directly into `out: &mut [i16]`.
/// Used whenever gain == 1.0 and no float mixing is needed (zero FP conversions, zero pop_front loops).
fn pop_chunk_i16_direct(
    queue: &Arc<Mutex<VecDeque<i16>>>,
    out: &mut [i16],
    compute_peaks: bool,
    primed: &mut bool,
) -> (f32, f32) {
    let mut avail = 0usize;
    if let Ok(mut q) = queue.lock() {
        if !*primed {
            if q.len() >= out.len() + PREBUF_CUSHION_SAMPLES {
                *primed = true;
            } else {
                out.fill(0);
                return (0.0, 0.0);
            }
        }
        avail = (q.len().min(out.len())) & !1;
        if avail > 0 {
            let (s1, s2) = q.as_slices();
            let n1 = s1.len().min(avail);
            out[..n1].copy_from_slice(&s1[..n1]);
            let rem = avail - n1;
            if rem > 0 {
                out[n1..avail].copy_from_slice(&s2[..rem]);
            }
            q.drain(..avail);
        }
        if avail < out.len() {
            *primed = false;
        }
    }
    if avail < out.len() {
        out[avail..].fill(0);
    }

    if !compute_peaks || avail == 0 {
        return (0.0, 0.0);
    }

    let mut max_l: u16 = 0;
    let mut max_r: u16 = 0;
    for pair in out[..avail].chunks_exact(2) {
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

/// Pop stereo-aligned samples via slice access into normalized `f32` (-1.0..=1.0 scaled by `gain`).
fn pop_chunk_f32(
    queue: &Arc<Mutex<VecDeque<i16>>>,
    out: &mut [f32],
    gain: f32,
    compute_peaks: bool,
    primed: &mut bool,
) -> (f32, f32) {
    let mut avail = 0usize;
    let scale = gain / 32768.0;
    if let Ok(mut q) = queue.lock() {
        if !*primed {
            if q.len() >= out.len() + PREBUF_CUSHION_SAMPLES {
                *primed = true;
            } else {
                out.fill(0.0);
                return (0.0, 0.0);
            }
        }
        avail = (q.len().min(out.len())) & !1;
        if avail > 0 {
            let (s1, s2) = q.as_slices();
            let n1 = s1.len().min(avail);
            for (dst, &src) in out[..n1].iter_mut().zip(s1[..n1].iter()) {
                *dst = src as f32 * scale;
            }
            let rem = avail - n1;
            if rem > 0 {
                for (dst, &src) in out[n1..avail].iter_mut().zip(s2[..rem].iter()) {
                    *dst = src as f32 * scale;
                }
            }
            q.drain(..avail);
        }
        if avail < out.len() {
            *primed = false;
        }
    }
    if avail < out.len() {
        out[avail..].fill(0.0);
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
}
