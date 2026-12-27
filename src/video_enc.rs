use crate::capture::TrackedNv12Frame;
use crate::compat::{self, GpuVendor};
use crate::config::{EncoderPreference, EncoderQualityPreset, RateControlMode, VideoCodec};
use crate::diag;
use crate::ring_buffer::ReplayRingBuffer;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::{implement, Interface, GUID, VARIANT};
use windows::Win32::Foundation::S_FALSE;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_PeakConstrainedVBR,
    eAVEncCommonRateControlMode_Quality, eAVEncH264VProfile_High, eAVEncH264VProfile_Main,
    eAVEncH265VProfile_Main_420_8, CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQuality,
    CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncCommonRealTime, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVEncVideoMaxNumRefFrame,
    CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMF2DBuffer, IMFActivate, IMFAsyncCallback,
    IMFAsyncCallback_Impl, IMFAsyncResult, IMFDXGIDeviceManager, IMFMediaEventGenerator,
    IMFMediaType, IMFSample, IMFShutdown, IMFTransform, METransformDrainComplete,
    METransformHaveOutput, METransformNeedInput, MFCreateDXGISurfaceBuffer, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFCreateTrackedSample, MFMediaType_Video,
    MFNominalRange_16_235, MFTEnumEx, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFVideoPrimaries_BT709,
    MFVideoTransferMatrix_BT709, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE,
    MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC_UNLOCK,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MFSampleExtension_CleanPoint, MFVideoTransFunc_709,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};

#[derive(Debug, Clone)]
pub struct EncoderStartOptions {
    pub codec: VideoCodec,
    pub encoder_preference: EncoderPreference,
    pub auto_codec_fallback: bool,
    pub allow_software_fallback: bool,
    pub quality_preset: EncoderQualityPreset,
    pub low_vram_dpb: bool,
    pub rate_control: RateControlMode,
    pub adapter_vendor: GpuVendor,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub gop_sec: u32,
}

#[derive(Debug, Clone)]
pub struct EncoderActiveInfo {
    pub codec: VideoCodec,
    pub encoder_name: String,
    pub is_hardware: bool,
    pub fell_back: bool,
    pub effective_bitrate_bps: u32,
}

/// Compute the effective video bitrate passed to both `ICodecAPI` and `SetOutputType`
/// (`MF_MT_AVG_BITRATE`) as well as `StreamMeta.video_bitrate_bps`.
pub fn effective_video_bitrate_bps(
    bitrate_bps: u32,
    rate_control: RateControlMode,
    vendor: GpuVendor,
) -> u32 {
    if rate_control == RateControlMode::Cbr && vendor == GpuVendor::Amd {
        // AMD AMF CBR can reject or misbehave above 100 Mbps on some driver branches.
        bitrate_bps.min(100_000_000)
    } else {
        bitrate_bps
    }
}

/// Bounded encoder input queue depth paired with `nv12_pool_size_for_fps` so at least 3 GPU
/// NV12 slots remain free for in-flight async HW MFT samples + the next capture `VideoProcessorBlt`.
pub fn encoder_queue_depth_for_fps(fps: u32) -> usize {
    if fps > 60 {
        5
    } else {
        3
    }
}

/// Generic RAII wrapper for transferring a COM interface across threads safely.
struct SendCom<T: Interface>(Option<*mut std::ffi::c_void>, std::marker::PhantomData<T>);

unsafe impl<T: Interface> Send for SendCom<T> {}

impl<T: Interface> SendCom<T> {
    fn new(iface: T) -> Self {
        Self(Some(iface.into_raw()), std::marker::PhantomData)
    }

    unsafe fn into_interface(mut self) -> T {
        let raw = self.0.take().expect("SendCom already consumed");
        T::from_raw(raw)
    }
}

impl<T: Interface> Drop for SendCom<T> {
    fn drop(&mut self) {
        if let Some(raw) = self.0.take() {
            unsafe {
                drop(T::from_raw(raw));
            }
        }
    }
}

/// Lock-free COM callback invoked by Media Foundation the instant an input `IMFTrackedSample`
/// is released by the HW MFT. Zero mutex contention on the 60-120fps hot path.
#[implement(IMFAsyncCallback)]
struct TrackedSlotReleaser {
    counter: Arc<AtomicU32>,
    released: AtomicBool,
}

impl TrackedSlotReleaser {
    fn release_once(&self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            self.counter.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl Drop for TrackedSlotReleaser {
    fn drop(&mut self) {
        self.release_once();
    }
}

impl IMFAsyncCallback_Impl for TrackedSlotReleaser_Impl {
    fn GetParameters(&self, pdwflags: *mut u32, pdwqueue: *mut u32) -> windows::core::Result<()> {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            if !pdwflags.is_null() {
                *pdwflags = 0;
            }
            if !pdwqueue.is_null() {
                *pdwqueue = 0;
            }
        }));
        Ok(())
    }

    fn Invoke(&self, _pasyncresult: Option<&IMFAsyncResult>) -> windows::core::Result<()> {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.release_once();
        }));
        Ok(())
    }
}

/// Lock-free heartbeat state monitored externally by `engine.rs` to detect wedged HW MFT drivers
/// that stop emitting `METransformHaveOutput` or hang inside `GetEvent`/`ProcessOutput`.
///
/// Tracks `pending_since_ms` (when unanswered frames first became pending, or the timestamp of the
/// last output while frames remain in flight) alongside `last_submit_attempt_ms` (refreshed on both
/// accepted submits and `TrySendError::Full`), resetting `pending_since_ms` whenever capture resumes
/// after a >2 s lull so normal 1-2 frame DPB latency never causes false positives.
struct MftWatchdog {
    epoch: Instant,
    submitted: AtomicU64,
    emitted: AtomicU64,
    pending_since_ms: AtomicU64,
    last_submit_attempt_ms: AtomicU64,
    worker_exited: AtomicBool,
}

impl MftWatchdog {
    const ACTIVE_LULL_RESET_MS: u64 = 2_000;

    fn new() -> Self {
        Self {
            epoch: Instant::now(),
            submitted: AtomicU64::new(0),
            emitted: AtomicU64::new(0),
            pending_since_ms: AtomicU64::new(0),
            last_submit_attempt_ms: AtomicU64::new(0),
            worker_exited: AtomicBool::new(false),
        }
    }

    #[inline]
    fn now_ms(&self) -> u64 {
        (self.epoch.elapsed().as_millis() as u64).max(1)
    }

    #[inline]
    fn note_submit(&self) {
        self.note_submit_at(self.now_ms());
    }

    #[inline]
    fn note_submit_at(&self, now_ms: u64) {
        let now = now_ms.max(1);
        self.submitted.fetch_add(1, Ordering::AcqRel);
        let prev = self.last_submit_attempt_ms.swap(now, Ordering::AcqRel);
        if prev == 0 || now.saturating_sub(prev) > Self::ACTIVE_LULL_RESET_MS {
            self.pending_since_ms.store(now, Ordering::Release);
        } else {
            let _ = self.pending_since_ms.compare_exchange(
                0,
                now,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    #[inline]
    fn note_submit_full(&self) {
        self.note_submit_full_at(self.now_ms());
    }

    #[inline]
    fn note_submit_full_at(&self, now_ms: u64) {
        let now = now_ms.max(1);
        let prev = self.last_submit_attempt_ms.swap(now, Ordering::AcqRel);
        if prev == 0 || now.saturating_sub(prev) > Self::ACTIVE_LULL_RESET_MS {
            self.pending_since_ms.store(now, Ordering::Release);
        } else {
            let _ = self.pending_since_ms.compare_exchange(
                0,
                now,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    #[inline]
    fn note_output(&self) {
        self.note_output_at(self.now_ms());
    }

    #[inline]
    fn note_output_at(&self, now_ms: u64) {
        let now = now_ms.max(1);
        let em = self.emitted.fetch_add(1, Ordering::AcqRel) + 1;
        let sub = self.submitted.load(Ordering::Acquire);
        if sub > em {
            self.pending_since_ms.store(now, Ordering::Release);
        } else {
            self.pending_since_ms.store(0, Ordering::Release);
        }
    }

    #[inline]
    fn reset_activity(&self) {
        self.pending_since_ms.store(0, Ordering::Release);
        self.last_submit_attempt_ms.store(0, Ordering::Release);
    }

    /// Returns true if capture is actively feeding the encoder (submit attempt within 2 s),
    /// at least 1 submitted frame has not been produced, and no output has arrived for `stall_timeout_ms`.
    fn is_stalled(&self, stall_timeout_ms: u64) -> bool {
        self.is_stalled_at(self.now_ms(), stall_timeout_ms)
    }

    fn is_stalled_at(&self, now_ms: u64, stall_timeout_ms: u64) -> bool {
        let now = now_ms.max(1);
        let sub = self.submitted.load(Ordering::Acquire);
        let em = self.emitted.load(Ordering::Acquire);
        if sub == 0 || sub <= em {
            return false;
        }
        let last_attempt = self.last_submit_attempt_ms.load(Ordering::Acquire);
        if last_attempt == 0 || now.saturating_sub(last_attempt) > Self::ACTIVE_LULL_RESET_MS {
            return false;
        }
        let since = self.pending_since_ms.load(Ordering::Acquire);
        since != 0 && now.saturating_sub(since) >= stall_timeout_ms
    }
}

pub struct GpuVideoFrame {
    pub tracked: TrackedNv12Frame,
    pub pts_100ns: i64,
    pub duration_100ns: i64,
}

unsafe impl Send for GpuVideoFrame {}

pub struct HardwareVideoEncoder {
    tx: Option<SyncSender<GpuVideoFrame>>,
    stop_flag: Arc<AtomicBool>,
    force_keyframe_flag: Arc<AtomicBool>,
    flush_flag: Arc<AtomicBool>,
    faulted_flag: Arc<AtomicBool>,
    watchdog: Arc<MftWatchdog>,
    active_info: EncoderActiveInfo,
    worker: Option<JoinHandle<()>>,
}

impl HardwareVideoEncoder {
    pub fn start(
        dxgi_manager: IMFDXGIDeviceManager,
        d3d_device: ID3D11Device,
        d3d_context: ID3D11DeviceContext,
        opts: EncoderStartOptions,
        ring: Arc<Mutex<ReplayRingBuffer>>,
    ) -> Result<Self, String> {
        // Scale bounded encoder queue below the NV12 pool (6/8 slots vs 3/5 queue depth = 3 slots
        // of headroom for in-flight async HW MFT samples + capture VideoProcessorBlt).
        let q_depth = encoder_queue_depth_for_fps(opts.fps);
        let (tx, rx) = mpsc::sync_channel::<GpuVideoFrame>(q_depth);
        let (init_tx, init_rx) = mpsc::channel::<Result<EncoderActiveInfo, String>>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let force_keyframe_flag = Arc::new(AtomicBool::new(false));
        let flush_flag = Arc::new(AtomicBool::new(false));
        let faulted_flag = Arc::new(AtomicBool::new(false));
        let watchdog = Arc::new(MftWatchdog::new());

        let stop_clone = stop_flag.clone();
        let fk_clone = force_keyframe_flag.clone();
        let flush_clone = flush_flag.clone();
        let fault_clone = faulted_flag.clone();
        let wd_clone = watchdog.clone();
        let send_mgr = SendCom::new(dxgi_manager);
        let send_dev = SendCom::new(d3d_device);
        let send_ctx = SendCom::new(d3d_context);

        let worker = thread::Builder::new()
            .name("video_enc".to_string())
            .spawn(move || {
                let _rt_guard =
                    crate::rt_prio::RtThreadGuard::enter(crate::rt_prio::RtProfile::Capture);
                unsafe {
                    let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
                    let manager = send_mgr.into_interface();
                    let dev = send_dev.into_interface();
                    let ctx = send_ctx.into_interface();

                    match init_best_mft(&manager, &opts) {
                        Ok(inited) => {
                            let initial_seq_ok = !inited.seq_hdr.is_empty();
                            if let Ok(mut rb) = ring.lock() {
                                rb.meta.codec = inited.info.codec;
                                rb.meta.video_bitrate_bps = inited.info.effective_bitrate_bps;
                                if initial_seq_ok {
                                    rb.update_video_seq_header(inited.seq_hdr.clone());
                                }
                            }
                            let _ = init_tx.send(Ok(inited.info.clone()));
                            let default_frame_dur_100ns: i64 =
                                (10_000_000u64 / opts.fps.max(1) as u64) as i64;
                            if inited.is_async {
                                run_async_hw_encoder_loop(
                                    &inited.mft,
                                    opts.width,
                                    opts.height,
                                    default_frame_dur_100ns,
                                    inited.info.codec,
                                    initial_seq_ok,
                                    rx,
                                    &stop_clone,
                                    &fk_clone,
                                    &flush_clone,
                                    &fault_clone,
                                    &wd_clone,
                                    &ring,
                                );
                            } else {
                                run_sync_sw_encoder_loop(
                                    &inited.mft,
                                    &dev,
                                    &ctx,
                                    opts.width,
                                    opts.height,
                                    default_frame_dur_100ns,
                                    inited.info.codec,
                                    initial_seq_ok,
                                    rx,
                                    &stop_clone,
                                    &fk_clone,
                                    &flush_clone,
                                    &fault_clone,
                                    &wd_clone,
                                    &ring,
                                );
                            }
                            if let Ok(sd) = inited.mft.cast::<IMFShutdown>() {
                                let _ = sd.Shutdown();
                            }
                            drop(inited.mft);
                            let _ = inited.activate.ShutdownObject();
                            drop(inited.activate);
                        }
                        Err(e) => {
                            diag::log_error("video_enc", &format!("init_best_mft failed: {}", e));
                            let _ = init_tx.send(Err(e));
                        }
                    }

                    drop(ctx);
                    drop(dev);
                    drop(manager);
                    if com_ok {
                        CoUninitialize();
                    }
                    wd_clone.worker_exited.store(true, Ordering::Release);
                }
            })
            .map_err(|e| format!("Spawn video encoder thread: {}", e))?;

        match init_rx.recv() {
            Ok(Ok(active_info)) => Ok(Self {
                tx: Some(tx),
                stop_flag,
                force_keyframe_flag,
                flush_flag,
                faulted_flag,
                watchdog,
                active_info,
                worker: Some(worker),
            }),
            Ok(Err(e)) => {
                let _ = worker.join();
                Err(e)
            }
            Err(_) => {
                let _ = worker.join();
                Err("Video encoder thread terminated during initialization".to_string())
            }
        }
    }

    pub fn active_info(&self) -> &EncoderActiveInfo {
        &self.active_info
    }

    pub fn is_faulted(&self) -> bool {
        self.faulted_flag.load(Ordering::Acquire)
    }

    /// External MFT hang watchdog check: returns true if encoded output has stalled for >= `timeout_ms`
    /// while capture frames are actively being submitted.
    pub fn is_stalled(&self, timeout_ms: u64) -> bool {
        self.watchdog.is_stalled(timeout_ms)
    }

    pub fn note_capture_paused_or_resumed(&self) {
        self.watchdog.reset_activity();
    }

    pub fn submit_frame(&self, frame: GpuVideoFrame) -> bool {
        if let Some(ref tx) = self.tx {
            match tx.try_send(frame) {
                Ok(()) => {
                    self.watchdog.note_submit();
                    true
                }
                Err(TrySendError::Full(_)) => {
                    self.watchdog.note_submit_full();
                    false
                }
                Err(TrySendError::Disconnected(_)) => false,
            }
        } else {
            false
        }
    }

    pub fn request_keyframe(&self) {
        self.force_keyframe_flag.store(true, Ordering::Release);
    }

    pub fn request_flush_and_keyframe(&self) {
        self.flush_flag.store(true, Ordering::Release);
        self.force_keyframe_flag.store(true, Ordering::Release);
        self.watchdog.reset_activity();
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.tx.take();
        if let Some(h) = self.worker.take() {
            // Wait up to 3.0s for clean MFT drain; if a buggy GPU driver wedged inside GetEvent(),
            // detach rather than deadlocking the capture recovery loop indefinitely.
            let deadline = Instant::now() + Duration::from_millis(3000);
            while !self.watchdog.worker_exited.load(Ordering::Acquire) && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(5));
            }
            if self.watchdog.worker_exited.load(Ordering::Acquire) {
                let _ = h.join();
            } else {
                diag::log_warn(
                    "video_enc",
                    "Video encoder thread did not exit within 3s (suspected MFT driver hang); detaching for recovery",
                );
            }
        }
    }
}

struct InitializedMft {
    mft: IMFTransform,
    activate: IMFActivate,
    seq_hdr: Vec<u8>,
    is_async: bool,
    info: EncoderActiveInfo,
}

fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

fn build_codec_chain(requested: VideoCodec, auto_fallback: bool) -> Vec<VideoCodec> {
    if !auto_fallback {
        return vec![requested];
    }
    match requested {
        VideoCodec::Av1 => vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
        VideoCodec::Hevc => vec![VideoCodec::Hevc, VideoCodec::H264],
        VideoCodec::H264 => vec![VideoCodec::H264],
    }
}

fn vendor_priority_score(
    enc_vendor: GpuVendor,
    pref: EncoderPreference,
    adapter_vendor: GpuVendor,
) -> i32 {
    match pref {
        EncoderPreference::Amd => if enc_vendor == GpuVendor::Amd { 0 } else { 10 },
        EncoderPreference::Nvidia => if enc_vendor == GpuVendor::Nvidia { 0 } else { 10 },
        EncoderPreference::Intel => if enc_vendor == GpuVendor::Intel { 0 } else { 10 },
        EncoderPreference::Auto | EncoderPreference::HardwareOnly => {
            if adapter_vendor != GpuVendor::Other && enc_vendor == adapter_vendor {
                0
            } else {
                5
            }
        }
        EncoderPreference::Software => 10,
    }
}

unsafe fn init_best_mft(
    dxgi_manager: &IMFDXGIDeviceManager,
    opts: &EncoderStartOptions,
) -> Result<InitializedMft, String> {
    let codec_chain = build_codec_chain(opts.codec, opts.auto_codec_fallback);
    let mut last_err = format!("No usable encoder found for {:?}", opts.codec);

    // 1. Hardware MFT pass (unless user explicitly requested CPU Software)
    if opts.encoder_preference != EncoderPreference::Software {
        for &codec in &codec_chain {
            match try_init_hw_mft_for_codec(dxgi_manager, codec, opts) {
                Ok(mut res) => {
                    res.info.fell_back = codec != opts.codec;
                    return Ok(res);
                }
                Err(e) => {
                    diag::log_warn(
                        "video_enc",
                        &format!("HW encoder for {:?} unavailable/failed: {}", codec, e),
                    );
                    last_err = e;
                }
            }
        }
    }

    // 2. Software CPU fallback pass (Microsoft H.264 Video Encoder MFT, built into every Windows 10/11)
    let allow_sw = opts.encoder_preference == EncoderPreference::Software
        || (opts.encoder_preference != EncoderPreference::HardwareOnly && opts.allow_software_fallback);

    if allow_sw {
        let sw_codecs: Vec<VideoCodec> = if opts.encoder_preference == EncoderPreference::Software {
            // Try requested first (if SW exists), then H.264 universal fallback
            if opts.codec == VideoCodec::H264 {
                vec![VideoCodec::H264]
            } else {
                vec![opts.codec, VideoCodec::H264]
            }
        } else {
            vec![VideoCodec::H264]
        };

        for codec in sw_codecs {
            match try_init_sw_mft_for_codec(codec, opts) {
                Ok(mut res) => {
                    res.info.fell_back =
                        opts.encoder_preference != EncoderPreference::Software || codec != opts.codec;
                    return Ok(res);
                }
                Err(e) => {
                    diag::log_warn(
                        "video_enc",
                        &format!("SW encoder for {:?} failed: {}", codec, e),
                    );
                    last_err = e;
                }
            }
        }
    }

    Err(last_err)
}

unsafe fn try_init_hw_mft_for_codec(
    dxgi_manager: &IMFDXGIDeviceManager,
    codec: VideoCodec,
    opts: &EncoderStartOptions,
) -> Result<InitializedMft, String> {
    let subtype = codec_to_subtype(codec);
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    // Include ASYNCMFT so Windows 11 Microsoft DX12 HW encoders are discovered alongside vendor HW MFTs;
    // configure_mft validates MFT_MESSAGE_SET_D3D_MANAGER so pure-CPU MFTs are automatically rejected here.
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    let mut pp_activate = std::ptr::null_mut();
    let mut count = 0u32;

    MFTEnumEx(
        MFT_CATEGORY_VIDEO_ENCODER,
        flags,
        None,
        Some(&out_info),
        &mut pp_activate,
        &mut count,
    )
    .map_err(|e| format!("MFTEnumEx({:?}): {}", codec, e))?;

    if count == 0 || pp_activate.is_null() {
        return Err(format!("Hardware encoder MFT not found for {:?}", codec));
    }

    let mut candidates: Vec<(i32, usize, String, IMFActivate)> = Vec::with_capacity(count as usize);
    let slice = std::slice::from_raw_parts_mut(pp_activate, count as usize);
    for (orig_idx, item) in slice.iter_mut().enumerate() {
        if let Some(act) = item.take() {
            let name = compat::read_activate_friendly_name(&act);
            let vendor = GpuVendor::from_name(&name);
            let score = vendor_priority_score(vendor, opts.encoder_preference, opts.adapter_vendor);
            candidates.push((score, orig_idx, name, act));
        }
    }
    CoTaskMemFree(Some(pp_activate as *const _));

    // Stable sort by vendor score (prefers capture GPU's vendor or user's chosen vendor)
    candidates.sort_by_key(|(score, orig_idx, _, _)| (*score, *orig_idx));

    let total_cands = candidates.len();
    let mut last_err = format!("No usable HW MFT candidate for {:?}", codec);
    for (cand_idx, (_score, _orig, friendly_name, act)) in candidates.into_iter().enumerate() {
        let mft = match act.ActivateObject::<IMFTransform>() {
            Ok(m) => m,
            Err(e) => {
                last_err = format!("Candidate #{} ({}) ActivateObject: {}", cand_idx + 1, friendly_name, e);
                continue;
            }
        };

        match configure_mft(&mft, Some(dxgi_manager), codec, subtype, opts, GpuVendor::from_name(&friendly_name)) {
            Ok((seq_hdr, eff_bitrate_bps)) => {
                diag::log_info(
                    "video_enc",
                    &format!(
                        "Initialized HW MFT #{}/{} '{}' ({:?} {}x{}@{}fps {}Mbps {:?})",
                        cand_idx + 1,
                        total_cands,
                        friendly_name,
                        codec,
                        opts.width,
                        opts.height,
                        opts.fps,
                        eff_bitrate_bps / 1_000_000,
                        opts.rate_control
                    ),
                );
                return Ok(InitializedMft {
                    mft,
                    activate: act,
                    seq_hdr,
                    is_async: true,
                    info: EncoderActiveInfo {
                        codec,
                        encoder_name: friendly_name,
                        is_hardware: true,
                        fell_back: false,
                        effective_bitrate_bps: eff_bitrate_bps,
                    },
                });
            }
            Err(e) => {
                diag::log_warn(
                    "video_enc",
                    &format!("HW MFT #{} '{}' rejected: {}", cand_idx + 1, friendly_name, e),
                );
                last_err = e;
                if let Ok(sd) = mft.cast::<IMFShutdown>() {
                    let _ = sd.Shutdown();
                }
                drop(mft);
                let _ = act.ShutdownObject();
            }
        }
    }

    Err(last_err)
}

unsafe fn try_init_sw_mft_for_codec(
    codec: VideoCodec,
    opts: &EncoderStartOptions,
) -> Result<InitializedMft, String> {
    let subtype = codec_to_subtype(codec);
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    let mut pp_activate = std::ptr::null_mut();
    let mut count = 0u32;

    MFTEnumEx(
        MFT_CATEGORY_VIDEO_ENCODER,
        flags,
        None,
        Some(&out_info),
        &mut pp_activate,
        &mut count,
    )
    .map_err(|e| format!("MFTEnumEx(SW {:?}): {}", codec, e))?;

    if count == 0 || pp_activate.is_null() {
        return Err(format!("Software encoder MFT not found for {:?}", codec));
    }

    let mut activates: Vec<(String, IMFActivate)> = Vec::with_capacity(count as usize);
    let slice = std::slice::from_raw_parts_mut(pp_activate, count as usize);
    for item in slice.iter_mut() {
        if let Some(act) = item.take() {
            let name = compat::read_activate_friendly_name(&act);
            activates.push((name, act));
        }
    }
    CoTaskMemFree(Some(pp_activate as *const _));

    let mut last_err = format!("No usable SW MFT candidate for {:?}", codec);
    for (friendly_name, act) in activates {
        let mft = match act.ActivateObject::<IMFTransform>() {
            Ok(m) => m,
            Err(e) => {
                last_err = format!("SW '{}' ActivateObject: {}", friendly_name, e);
                continue;
            }
        };

        match configure_mft(&mft, None, codec, subtype, opts, GpuVendor::Microsoft) {
            Ok((seq_hdr, eff_bitrate_bps)) => {
                diag::log_info(
                    "video_enc",
                    &format!(
                        "Initialized Software CPU MFT '{}' ({:?} {}x{}@{}fps {}Mbps)",
                        friendly_name,
                        codec,
                        opts.width,
                        opts.height,
                        opts.fps,
                        eff_bitrate_bps / 1_000_000
                    ),
                );
                return Ok(InitializedMft {
                    mft,
                    activate: act,
                    seq_hdr,
                    is_async: false,
                    info: EncoderActiveInfo {
                        codec,
                        encoder_name: format!("{} (CPU)", friendly_name),
                        is_hardware: false,
                        fell_back: true,
                        effective_bitrate_bps: eff_bitrate_bps,
                    },
                });
            }
            Err(e) => {
                diag::log_warn(
                    "video_enc",
                    &format!("SW MFT '{}' rejected: {}", friendly_name, e),
                );
                last_err = e;
                if let Ok(sd) = mft.cast::<IMFShutdown>() {
                    let _ = sd.Shutdown();
                }
                drop(mft);
                let _ = act.ShutdownObject();
            }
        }
    }

    Err(last_err)
}

fn codec_to_subtype(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::Av1 => MFVideoFormat_AV1,
    }
}

/// Check `ICodecAPI::IsModifiable` before calling `SetValue` for cross-vendor safety
/// (skips read-only properties where drivers explicitly return `S_FALSE`).
unsafe fn set_codec_api_checked(capi: &ICodecAPI, key: &GUID, val: &VARIANT) -> bool {
    if capi.IsModifiable(key) == S_FALSE {
        return false;
    }
    capi.SetValue(key, val).is_ok()
}

unsafe fn configure_mft(
    mft: &IMFTransform,
    dxgi_manager: Option<&IMFDXGIDeviceManager>,
    codec: VideoCodec,
    subtype: GUID,
    opts: &EncoderStartOptions,
    enc_vendor: GpuVendor,
) -> Result<(Vec<u8>, u32), String> {
    if let Some(mgr) = dxgi_manager {
        if let Ok(attrs) = mft.GetAttributes() {
            let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
            // Note: Do NOT set MF_LOW_LATENCY on AMD H.264 MFT — it triggers the same
            // non-standard intra-refresh/low-delay mode as CODECAPI_AVEncCommonLowLatency
            // that breaks Windows MF H.264 decoding (verified in hw_e2e_tests).
        }
        mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)
            .map_err(|e| format!("MFT_MESSAGE_SET_D3D_MANAGER: {}", e))?;
    }

    let eff_vendor = if enc_vendor != GpuVendor::Other {
        enc_vendor
    } else {
        opts.adapter_vendor
    };
    let eff_bitrate_bps = effective_video_bitrate_bps(opts.bitrate_bps, opts.rate_control, eff_vendor);

    if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
        match opts.rate_control {
            RateControlMode::Cbr => {
                let v = VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32);
                let _ = set_codec_api_checked(&codec_api, &CODECAPI_AVEncCommonRateControlMode, &v);
            }
            RateControlMode::Quality => {
                let v = VARIANT::from(eAVEncCommonRateControlMode_Quality.0 as u32);
                if set_codec_api_checked(&codec_api, &CODECAPI_AVEncCommonRateControlMode, &v) {
                    let q_val = ((eff_bitrate_bps / 1_000_000).clamp(10, 100) * 65 / 100 + 30)
                        .clamp(55, 95);
                    let v_q = VARIANT::from(q_val);
                    let _ = set_codec_api_checked(&codec_api, &CODECAPI_AVEncCommonQuality, &v_q);
                } else {
                    let v_vbr =
                        VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32);
                    let _ = set_codec_api_checked(
                        &codec_api,
                        &CODECAPI_AVEncCommonRateControlMode,
                        &v_vbr,
                    );
                }
            }
            RateControlMode::Vbr => {
                let v_rc = VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32);
                if !set_codec_api_checked(&codec_api, &CODECAPI_AVEncCommonRateControlMode, &v_rc) {
                    let v_cbr = VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32);
                    let _ = set_codec_api_checked(
                        &codec_api,
                        &CODECAPI_AVEncCommonRateControlMode,
                        &v_cbr,
                    );
                }
            }
        }
        let v_br = VARIANT::from(eff_bitrate_bps);
        let _ = set_codec_api_checked(&codec_api, &CODECAPI_AVEncCommonMeanBitRate, &v_br);

        // Omit MaxBitRate under AMD CBR; preserve 1.5x peak headroom for VBR/Quality.
        if !(opts.rate_control == RateControlMode::Cbr && eff_vendor == GpuVendor::Amd) {
            let max_br = match opts.rate_control {
                RateControlMode::Cbr => eff_bitrate_bps,
                _ => (eff_bitrate_bps as u64 * 3 / 2).min(u32::MAX as u64) as u32,
            };
            let v_max_br = VARIANT::from(max_br);
            let _ = set_codec_api_checked(&codec_api, &CODECAPI_AVEncCommonMaxBitRate, &v_max_br);
        }

        // 1.0s VBV buffer size in bytes prevents extreme multi-MB single-IDR spikes during playback/seeking
        let vbv_bytes = (eff_bitrate_bps / 8).max(256 * 1024);
        let v_vbv = VARIANT::from(vbv_bytes);
        let _ = set_codec_api_checked(&codec_api, &CODECAPI_AVEncCommonBufferSize, &v_vbv);

        let gop_frames = (opts.fps * opts.gop_sec.max(1)).max(15);
        let v_gop = VARIANT::from(gop_frames);
        let _ = set_codec_api_checked(&codec_api, &CODECAPI_AVEncMPVGOPSize, &v_gop);

        // Minimize VCN / NVENC / QSV silicon load: Speed (33) or Balanced (66), 0 B-frames,
        // Real-Time + Low-Latency, plus optional DPB=1 for lower dedicated VRAM footprint.
        let qvs_val: u32 = match opts.quality_preset {
            EncoderQualityPreset::Speed => 33,
            EncoderQualityPreset::Balanced => 66,
        };
        let v_speed = VARIANT::from(qvs_val);
        let qvs_ok = set_codec_api_checked(&codec_api, &CODECAPI_AVEncCommonQualityVsSpeed, &v_speed);
        let v_bframes = VARIANT::from(0u32);
        let bf_ok = set_codec_api_checked(&codec_api, &CODECAPI_AVEncMPVDefaultBPictureCount, &v_bframes);
        let v_rt = VARIANT::from(true);
        let rt_ok = set_codec_api_checked(&codec_api, &CODECAPI_AVEncCommonRealTime, &v_rt);
        // Note: Do NOT set CODECAPI_AVEncCommonLowLatency here — AMD H.264 MFT interprets it as
        // intra-refresh / non-IDR mode that breaks standard MP4 decoding. CODECAPI_AVLowLatencyMode
        // works cleanly across AMD H.264/HEVC/AV1, NVENC, QSV, and SW MFTs.
        let v_ll = VARIANT::from(true);
        let llm_ok = set_codec_api_checked(&codec_api, &CODECAPI_AVLowLatencyMode, &v_ll);
        let dpb1_ok = if opts.low_vram_dpb {
            let v_ref = VARIANT::from(1u32);
            set_codec_api_checked(&codec_api, &CODECAPI_AVEncVideoMaxNumRefFrame, &v_ref)
        } else {
            false
        };
        diag::log_info(
            "video_enc",
            &format!(
                "ICodecAPI hygiene (vendor={:?}): preset={:?}({}) dpb1={}({:?}) speed={} bframes0={} realtime={} lowlat_mode={} br={}Mbps",
                eff_vendor,
                opts.quality_preset,
                qvs_val,
                dpb1_ok,
                opts.low_vram_dpb,
                qvs_ok,
                bf_ok,
                rt_ok,
                llm_ok,
                eff_bitrate_bps / 1_000_000
            ),
        );
    }

    // Try preferred profile, falling back to Main and then default profile for broad GPU driver compatibility
    let profile_candidates: &[Option<u32>] = match codec {
        VideoCodec::H264 => &[
            Some(eAVEncH264VProfile_High.0 as u32),
            Some(eAVEncH264VProfile_Main.0 as u32),
            None,
        ],
        VideoCodec::Hevc => &[Some(eAVEncH265VProfile_Main_420_8.0 as u32), None],
        VideoCodec::Av1 => &[None],
    };

    let mut out_set_ok = false;
    let mut last_out_err = String::new();
    // Explicitly advertise BT.709 Limited color metadata on BOTH output and input IMFMediaTypes
    // so HW MFTs emit bitstream VUI matching our MP4 `colr` (nclx BT.709 16-235), with graceful
    // fallback if a driver rejects color attributes on SetOutputType.
    'out_setup: for with_color_tags in [true, false] {
        for &prof in profile_candidates {
            let out_type: IMFMediaType =
                MFCreateMediaType().map_err(|e| format!("MFCreateMediaType(out): {}", e))?;
            out_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("{e}"))?;
            out_type
                .SetGUID(&MF_MT_SUBTYPE, &subtype)
                .map_err(|e| format!("{e}"))?;
            out_type
                .SetUINT32(&MF_MT_AVG_BITRATE, eff_bitrate_bps)
                .map_err(|e| format!("{e}"))?;
            out_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| format!("{e}"))?;
            out_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(opts.width, opts.height))
                .map_err(|e| format!("{e}"))?;
            out_type
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(opts.fps, 1))
                .map_err(|e| format!("{e}"))?;
            out_type
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
                .map_err(|e| format!("{e}"))?;
            if with_color_tags {
                let _ = out_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
                let _ = out_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
                let _ = out_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
                let _ = out_type
                    .SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
            }
            if let Some(p) = prof {
                let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, p);
            }

            match mft.SetOutputType(0, &out_type, 0) {
                Ok(()) => {
                    out_set_ok = true;
                    break 'out_setup;
                }
                Err(e) => {
                    last_out_err = format!(
                        "SetOutputType({:?} {}x{}@{} prof={:?} color_tags={}): {}",
                        codec, opts.width, opts.height, opts.fps, prof, with_color_tags, e
                    );
                }
            }
        }
    }
    if !out_set_ok {
        return Err(last_out_err);
    }

    // Try BT.709-tagged NV12 input first, falling back to minimal NV12 for legacy drivers/SW MFTs
    let mut in_set_ok = false;
    let mut last_in_err = String::new();
    for with_color_tags in [true, false] {
        let in_type: IMFMediaType =
            MFCreateMediaType().map_err(|e| format!("MFCreateMediaType(in): {}", e))?;
        in_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("{e}"))?;
        in_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(|e| format!("{e}"))?;
        in_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| format!("{e}"))?;
        in_type
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(opts.width, opts.height))
            .map_err(|e| format!("{e}"))?;
        in_type
            .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(opts.fps, 1))
            .map_err(|e| format!("{e}"))?;
        in_type
            .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
            .map_err(|e| format!("{e}"))?;
        if with_color_tags {
            let _ = in_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
            let _ = in_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            let _ = in_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
            let _ = in_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
        }
        match mft.SetInputType(0, &in_type, 0) {
            Ok(()) => {
                in_set_ok = true;
                break;
            }
            Err(e) => {
                last_in_err = format!("SetInputType(NV12 tags={}): {}", with_color_tags, e);
            }
        }
    }
    if !in_set_ok {
        return Err(last_in_err);
    }

    let seq_hdr = extract_seq_header(mft);

    mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
        .map_err(|e| format!("BEGIN_STREAMING: {}", e))?;
    mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
        .map_err(|e| format!("START_OF_STREAM: {}", e))?;

    Ok((seq_hdr, eff_bitrate_bps))
}

unsafe fn extract_seq_header(mft: &IMFTransform) -> Vec<u8> {
    if let Ok(cur_out) = mft.GetOutputCurrentType(0) {
        if let Ok(len) = cur_out.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
            if len > 0 {
                let mut buf = vec![0u8; len as usize];
                let mut actual = 0u32;
                if cur_out
                    .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, Some(&mut actual))
                    .is_ok()
                {
                    buf.truncate(actual as usize);
                    return buf;
                }
            }
        }
    }
    Vec::new()
}

struct OutputStreamState {
    proven_clean_point: bool,
    seq_hdr_cached: bool,
    pending_pts: VecDeque<i64>,
    last_out_pts: i64,
    consecutive_errors: u32,
}

impl OutputStreamState {
    fn new(seq_hdr_cached: bool) -> Self {
        Self {
            proven_clean_point: false,
            seq_hdr_cached,
            pending_pts: VecDeque::with_capacity(32),
            last_out_pts: -1,
            consecutive_errors: 0,
        }
    }

    fn note_input_pts(&mut self, pts_100ns: i64) {
        if self.pending_pts.len() >= 32 {
            self.pending_pts.pop_front();
        }
        self.pending_pts.push_back(pts_100ns);
    }

    fn on_flush(&mut self) {
        self.pending_pts.clear();
    }

    fn resolve_output_pts(&mut self, mft_pts: Option<i64>, default_dur_100ns: i64) -> i64 {
        let queued = self.pending_pts.pop_front();
        let chosen = match mft_pts {
            Some(p) if p >= 0 && (self.last_out_pts < 0 || p > self.last_out_pts) => p,
            _ => match queued {
                Some(q) if self.last_out_pts < 0 || q > self.last_out_pts => q,
                _ => {
                    if self.last_out_pts < 0 {
                        0
                    } else {
                        self.last_out_pts.saturating_add(default_dur_100ns.max(1))
                    }
                }
            },
        };
        // Allow small sub-ms rounding tolerance (e.g. 90kHz <-> 100ns quantization = ±112 ticks,
        // capped well below a quarter frame) so an internal MFT drop + 1-tick rounding never leaves
        // the already-emitted frame's PTS stuck at the front of `pending_pts`.
        let jitter_tol = (default_dur_100ns.max(0) / 4).min(2_000);
        let drain_cutoff = chosen.saturating_add(jitter_tol);
        while self.pending_pts.front().is_some_and(|&q| q <= drain_cutoff) {
            self.pending_pts.pop_front();
        }
        self.last_out_pts = chosen;
        chosen
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn run_async_hw_encoder_loop(
    mft: &IMFTransform,
    width: u32,
    height: u32,
    default_frame_dur_100ns: i64,
    codec: VideoCodec,
    initial_seq_ok: bool,
    rx: Receiver<GpuVideoFrame>,
    stop: &AtomicBool,
    force_keyframe: &AtomicBool,
    flush_req: &AtomicBool,
    faulted: &AtomicBool,
    watchdog: &MftWatchdog,
    ring: &Arc<Mutex<ReplayRingBuffer>>,
) {
    let Ok(event_gen) = mft.cast::<IMFMediaEventGenerator>() else {
        faulted.store(true, Ordering::Release);
        return;
    };
    let codec_api_opt = mft.cast::<ICodecAPI>().ok();

    let mut draining = false;
    let mut frames_submitted: u64 = 0;
    let mut pending_sample: Option<(IMFSample, i64, u8)> = None;
    let mut cached_nv12_len: Option<u32> = None;
    let mut out_state = OutputStreamState::new(initial_seq_ok);
    let mut input_err_streak: u32 = 0;

    let stream_info = mft.GetOutputStreamInfo(0).unwrap_or_default();
    let provides_samples = (stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
    let cached_out_sample = if !provides_samples {
        let cb = stream_info.cbSize.max(2 * 1024 * 1024);
        if let (Ok(s), Ok(b)) = (MFCreateSample(), MFCreateMemoryBuffer(cb)) {
            let _ = s.AddBuffer(&b);
            Some(s)
        } else {
            None
        }
    } else {
        None
    };

    loop {
        let Ok(event) = event_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) else {
            if !stop.load(Ordering::Relaxed) && !draining {
                diag::log_warn("video_enc", "HW MFT GetEvent failed unexpectedly; signaling recovery");
                faulted.store(true, Ordering::Release);
            }
            break;
        };
        let Ok(ev_type) = event.GetType() else {
            if !stop.load(Ordering::Relaxed) && !draining {
                faulted.store(true, Ordering::Release);
            }
            break;
        };

        if ev_type == METransformNeedInput.0 as u32 {
            if draining {
                continue;
            }
            if stop.load(Ordering::Relaxed) {
                pending_sample = None;
                if frames_submitted == 0 {
                    let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                    break;
                }
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                if mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0).is_ok() {
                    draining = true;
                    continue;
                } else {
                    break;
                }
            }

            if let Some((sample, sample_pts, retries)) = pending_sample.take() {
                if force_keyframe.swap(false, Ordering::AcqRel) {
                    if let Some(ref capi) = codec_api_opt {
                        let v_one = VARIANT::from(1u32);
                        let _ = set_codec_api_checked(capi, &CODECAPI_AVEncVideoForceKeyFrame, &v_one);
                    }
                }
                match mft.ProcessInput(0, &sample, 0) {
                    Ok(()) => {
                        frames_submitted += 1;
                        input_err_streak = 0;
                        out_state.note_input_pts(sample_pts);
                    }
                    Err(e) if e.code() == MF_E_NOTACCEPTING && retries < 3 => {
                        pending_sample = Some((sample, sample_pts, retries + 1));
                    }
                    Err(e) => {
                        input_err_streak += 1;
                        if input_err_streak == 1 || input_err_streak % 15 == 0 {
                            diag::log_warn(
                                "video_enc",
                                &format!(
                                    "HW ProcessInput retry failed (streak={}): {}",
                                    input_err_streak, e
                                ),
                            );
                        }
                        if let Ok(mut rb) = ring.lock() {
                            rb.dropped_frames_total += 1;
                        }
                        if input_err_streak >= 15 {
                            diag::log_error(
                                "video_enc",
                                "Consecutive HW ProcessInput failures reached limit; triggering recovery",
                            );
                            faulted.store(true, Ordering::Release);
                            break;
                        }
                    }
                }
                continue;
            }

            match rx.recv() {
                Ok(frame) => {
                    let frame_pts = frame.pts_100ns;
                    let flushed = flush_req.swap(false, Ordering::AcqRel);
                    if flushed {
                        let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                        let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
                        frames_submitted = 0;
                        out_state.on_flush();
                    }
                    if force_keyframe.swap(false, Ordering::AcqRel) {
                        if let Some(ref capi) = codec_api_opt {
                            let v_one = VARIANT::from(1u32);
                            let _ = set_codec_api_checked(
                                capi,
                                &CODECAPI_AVEncVideoForceKeyFrame,
                                &v_one,
                            );
                        }
                    }
                    if let Ok(sample) =
                        make_dxgi_tracked_sample(frame, width, height, &mut cached_nv12_len)
                    {
                        match mft.ProcessInput(0, &sample, 0) {
                            Ok(()) => {
                                frames_submitted += 1;
                                input_err_streak = 0;
                                out_state.note_input_pts(frame_pts);
                            }
                            Err(e) if e.code() == MF_E_NOTACCEPTING && pending_sample.is_none() => {
                                // MFT was momentarily not ready (e.g. right after COMMAND_FLUSH);
                                // hold this sample for the next METransformNeedInput without dropping it.
                                pending_sample = Some((sample, frame_pts, 0));
                                if flushed {
                                    force_keyframe.store(true, Ordering::Release);
                                }
                            }
                            Err(e) => {
                                input_err_streak += 1;
                                if input_err_streak == 1 || input_err_streak % 15 == 0 {
                                    diag::log_warn(
                                        "video_enc",
                                        &format!("HW ProcessInput failed (streak={}): {}", input_err_streak, e),
                                    );
                                }
                                if let Ok(mut rb) = ring.lock() {
                                    rb.dropped_frames_total += 1;
                                }
                                if input_err_streak >= 15 {
                                    diag::log_error(
                                        "video_enc",
                                        "Consecutive HW ProcessInput failures reached limit; triggering recovery",
                                    );
                                    faulted.store(true, Ordering::Release);
                                    break;
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    if frames_submitted == 0 {
                        let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                        break;
                    }
                    let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                    if mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0).is_ok() {
                        draining = true;
                    } else {
                        break;
                    }
                }
            }
        } else if ev_type == METransformHaveOutput.0 as u32 {
            if drain_one_output(
                mft,
                codec,
                default_frame_dur_100ns,
                provides_samples,
                &cached_out_sample,
                ring,
                &mut out_state,
            ) {
                watchdog.note_output();
            }
            if out_state.consecutive_errors >= 15 {
                diag::log_error(
                    "video_enc",
                    "Consecutive HW ProcessOutput failures reached limit; triggering recovery",
                );
                faulted.store(true, Ordering::Release);
                break;
            }
        } else if ev_type == METransformDrainComplete.0 as u32 {
            break;
        }
    }
}

/// Synchronous software CPU MFT loop (universal compatibility fallback for VMs / GPUs without HW MFT).
/// Copies GPU NV12 texture into a single reusable staging texture and encodes via synchronous MFT.
#[allow(clippy::too_many_arguments)]
unsafe fn run_sync_sw_encoder_loop(
    mft: &IMFTransform,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    width: u32,
    height: u32,
    default_frame_dur_100ns: i64,
    codec: VideoCodec,
    initial_seq_ok: bool,
    rx: Receiver<GpuVideoFrame>,
    stop: &AtomicBool,
    force_keyframe: &AtomicBool,
    flush_req: &AtomicBool,
    faulted: &AtomicBool,
    watchdog: &MftWatchdog,
    ring: &Arc<Mutex<ReplayRingBuffer>>,
) {
    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging_opt = None;
    if device
        .CreateTexture2D(&staging_desc, None, Some(&mut staging_opt))
        .is_err()
    {
        faulted.store(true, Ordering::Release);
        return;
    }
    let Some(staging) = staging_opt else {
        faulted.store(true, Ordering::Release);
        return;
    };

    let nv12_bytes = width * height * 3 / 2;
    let Ok(in_buf) = MFCreateMemoryBuffer(nv12_bytes) else {
        faulted.store(true, Ordering::Release);
        return;
    };
    let Ok(in_sample) = MFCreateSample() else {
        faulted.store(true, Ordering::Release);
        return;
    };
    if in_sample.AddBuffer(&in_buf).is_err() {
        faulted.store(true, Ordering::Release);
        return;
    }

    let codec_api_opt = mft.cast::<ICodecAPI>().ok();
    let stream_info = mft.GetOutputStreamInfo(0).unwrap_or_default();
    let provides_samples = (stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
    let cached_out_sample = if !provides_samples {
        let cb = stream_info.cbSize.max(2 * 1024 * 1024);
        if let (Ok(s), Ok(b)) = (MFCreateSample(), MFCreateMemoryBuffer(cb)) {
            let _ = s.AddBuffer(&b);
            Some(s)
        } else {
            None
        }
    } else {
        None
    };

    let mut out_state = OutputStreamState::new(initial_seq_ok);
    let mut input_err_streak: u32 = 0;

    while let Ok(frame) = rx.recv() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if flush_req.swap(false, Ordering::AcqRel) {
            let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            out_state.on_flush();
        }
        if force_keyframe.swap(false, Ordering::AcqRel) {
            if let Some(ref capi) = codec_api_opt {
                let v_one = VARIANT::from(1u32);
                let _ = set_codec_api_checked(capi, &CODECAPI_AVEncVideoForceKeyFrame, &v_one);
            }
        }

        context.CopyResource(&staging, &frame.tracked.texture);
        // Release GPU pool slot immediately after staging copy finishes
        drop(frame.tracked);

        let mut copied_ok = false;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        if context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .is_ok()
        {
            let mut dst_ptr = std::ptr::null_mut();
            if in_buf.Lock(&mut dst_ptr, None, None).is_ok() {
                let src_base = mapped.pData as *const u8;
                let pitch = mapped.RowPitch as usize;
                let w = width as usize;
                let h = height as usize;
                let uv_h = h / 2;
                // Copy Y plane row by row
                for y in 0..h {
                    std::ptr::copy_nonoverlapping(
                        src_base.add(y * pitch),
                        dst_ptr.add(y * w),
                        w,
                    );
                }
                // Copy interleaved UV plane row by row
                let uv_src = src_base.add(h * pitch);
                let uv_dst = dst_ptr.add(h * w);
                for y in 0..uv_h {
                    std::ptr::copy_nonoverlapping(
                        uv_src.add(y * pitch),
                        uv_dst.add(y * w),
                        w,
                    );
                }
                let _ = in_buf.Unlock();
                let _ = in_buf.SetCurrentLength(nv12_bytes);
                copied_ok = true;
            }
            context.Unmap(&staging, 0);
        }
        if !copied_ok {
            continue;
        }

        let _ = in_sample.SetSampleTime(frame.pts_100ns);
        let _ = in_sample.SetSampleDuration(frame.duration_100ns);

        let input_accepted = match mft.ProcessInput(0, &in_sample, 0) {
            Ok(()) => true,
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                // Drain queued output packets from the synchronous MFT, then retry ProcessInput once
                while drain_one_output(
                    mft,
                    codec,
                    default_frame_dur_100ns,
                    provides_samples,
                    &cached_out_sample,
                    ring,
                    &mut out_state,
                ) {
                    watchdog.note_output();
                }
                mft.ProcessInput(0, &in_sample, 0).is_ok()
            }
            Err(_) => false,
        };
        if input_accepted {
            input_err_streak = 0;
            out_state.note_input_pts(frame.pts_100ns);
            // Drain all available output packets synchronously
            while drain_one_output(
                mft,
                codec,
                default_frame_dur_100ns,
                provides_samples,
                &cached_out_sample,
                ring,
                &mut out_state,
            ) {
                watchdog.note_output();
            }
            if out_state.consecutive_errors >= 15 {
                diag::log_error(
                    "video_enc",
                    "Consecutive SW ProcessOutput failures reached limit; triggering recovery",
                );
                faulted.store(true, Ordering::Release);
                break;
            }
        } else {
            input_err_streak += 1;
            if let Ok(mut rb) = ring.lock() {
                rb.dropped_frames_total += 1;
            }
            if input_err_streak >= 15 {
                diag::log_error(
                    "video_enc",
                    "Consecutive SW ProcessInput failures reached limit; triggering recovery",
                );
                faulted.store(true, Ordering::Release);
                break;
            }
        }
    }

    let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
    let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
    for _ in 0..32 {
        if !drain_one_output(
            mft,
            codec,
            default_frame_dur_100ns,
            provides_samples,
            &cached_out_sample,
            ring,
            &mut out_state,
        ) {
            break;
        }
    }
}

unsafe fn make_dxgi_tracked_sample(
    frame: GpuVideoFrame,
    width: u32,
    height: u32,
    cached_nv12_len: &mut Option<u32>,
) -> Result<IMFSample, String> {
    let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &frame.tracked.texture, 0, false)
        .map_err(|e| format!("MFCreateDXGISurfaceBuffer: {}", e))?;

    let len = match *cached_nv12_len {
        Some(l) => l,
        None => {
            let l = if let Ok(buf2d) = buf.cast::<IMF2DBuffer>() {
                buf2d.GetContiguousLength().unwrap_or(width * height * 3 / 2)
            } else {
                width * height * 3 / 2
            };
            *cached_nv12_len = Some(l);
            l
        }
    };
    let _ = buf.SetCurrentLength(len);

    // Attach lock-free SlotLease releaser via IMFTrackedSample::SetAllocator
    let sample: IMFSample = match MFCreateTrackedSample() {
        Ok(tracked_sample) => {
            let releaser: IMFAsyncCallback = TrackedSlotReleaser {
                counter: frame.tracked.lease.into_raw_counter(),
                released: AtomicBool::new(false),
            }
            .into();
            let _ = tracked_sample.SetAllocator(&releaser, None);
            tracked_sample
                .cast()
                .map_err(|e| format!("Cast tracked IMFSample: {}", e))?
        }
        Err(_) => MFCreateSample().map_err(|e| format!("MFCreateSample: {}", e))?,
    };

    sample.AddBuffer(&buf).map_err(|e| format!("AddBuffer: {}", e))?;
    sample
        .SetSampleTime(frame.pts_100ns)
        .map_err(|e| format!("SetSampleTime: {}", e))?;
    sample
        .SetSampleDuration(frame.duration_100ns)
        .map_err(|e| format!("SetSampleDuration: {}", e))?;
    Ok(sample)
}

/// Returns `true` if a compressed output sample was emitted.
unsafe fn drain_one_output(
    mft: &IMFTransform,
    codec: VideoCodec,
    default_frame_dur_100ns: i64,
    provides_samples: bool,
    cached_out_sample: &Option<IMFSample>,
    ring: &Arc<Mutex<ReplayRingBuffer>>,
    out_state: &mut OutputStreamState,
) -> bool {
    for _attempt in 0..3 {
        let alloc_sample = if !provides_samples {
            if let Some(ref s) = cached_out_sample {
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

        let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(alloc_sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        };
        let mut status = 0u32;

        let res = mft.ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status);

        let out_sample = std::mem::ManuallyDrop::into_inner(out_buf.pSample);
        let _out_events = std::mem::ManuallyDrop::into_inner(out_buf.pEvents);

        match res {
            Ok(()) => {
                out_state.consecutive_errors = 0;
                let mut produced = false;
                if let Some(sample) = out_sample {
                    if let Ok(mbuf) = sample.ConvertToContiguousBuffer() {
                        let mut ptr = std::ptr::null_mut();
                        let mut cur_len = 0u32;
                        if mbuf.Lock(&mut ptr, None, Some(&mut cur_len)).is_ok() {
                            if !ptr.is_null() && cur_len > 0 {
                                let raw_slice = std::slice::from_raw_parts(ptr, cur_len as usize);
                                let pts = out_state.resolve_output_pts(
                                    sample.GetSampleTime().ok(),
                                    default_frame_dur_100ns,
                                );
                                let dur = sample
                                    .GetSampleDuration()
                                    .ok()
                                    .filter(|&d| d > 0)
                                    .unwrap_or(default_frame_dur_100ns);
                                let clean_pt = sample
                                    .GetUINT32(&MFSampleExtension_CleanPoint)
                                    .unwrap_or(0)
                                    != 0;
                                if clean_pt {
                                    out_state.proven_clean_point = true;
                                }
                                // Once an encoder has proven it sets MFSampleExtension_CleanPoint,
                                // skip bitstream scanning on non-cleanpoint P-frames (zero CPU cost!).
                                let is_keyframe = clean_pt
                                    || (!out_state.proven_clean_point
                                        && detect_idr_fallback(codec, raw_slice));

                                // Critical encoding reliability guard:
                                // Many HW MFTs leave MF_MT_MPEG_SEQUENCE_HEADER empty at startup and
                                // only emit inline VPS/SPS/PPS on the very first IDR frame. Extract
                                // and cache parameter sets into ring.meta.video_seq_header so clips
                                // saved hours later (after ring wraparound!) ALWAYS have valid headers!
                                let extracted_seq = if is_keyframe && !out_state.seq_hdr_cached {
                                    let seq = extract_parameter_sets_from_packet(codec, raw_slice);
                                    if !seq.is_empty() {
                                        out_state.seq_hdr_cached = true;
                                        Some(seq)
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                };

                                if let Ok(mut rb) = ring.lock() {
                                    if let Some(seq) = extracted_seq {
                                        rb.update_video_seq_header(seq);
                                    }
                                    rb.push_video_slice(raw_slice, pts, dur, is_keyframe);
                                }
                                produced = true;
                            }
                            let _ = mbuf.Unlock();
                        }
                    }
                }
                return produced;
            }
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                if let Ok(new_type) = mft.GetOutputAvailableType(0, 0) {
                    let _ = mft.SetOutputType(0, &new_type, 0);
                    let seq = extract_seq_header(mft);
                    if !seq.is_empty() {
                        out_state.seq_hdr_cached = true;
                        if let Ok(mut rb) = ring.lock() {
                            rb.update_video_seq_header(seq);
                        }
                    } else {
                        out_state.seq_hdr_cached = false;
                    }
                    continue;
                }
                return false;
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return false,
            Err(e) => {
                out_state.consecutive_errors = out_state.consecutive_errors.saturating_add(1);
                if out_state.consecutive_errors == 1 || out_state.consecutive_errors % 15 == 0 {
                    diag::log_warn(
                        "video_enc",
                        &format!(
                            "ProcessOutput failed (streak={}): {}",
                            out_state.consecutive_errors, e
                        ),
                    );
                }
                return false;
            }
        }
    }
    false
}

/// Strip ISO/IEC 14496-10 / H.265 `trailing_zero_8bits` padding from parameter-set NALUs
/// (valid RBSPs always end with a non-zero byte containing `rbsp_stop_one_bit`).
#[inline]
pub fn trim_param_set_trailing_zeros(nalu: &[u8], min_len: usize) -> &[u8] {
    let mut end = nalu.len();
    while end > min_len && nalu[end - 1] == 0 {
        end -= 1;
    }
    &nalu[..end]
}

/// Extract Annex-B parameter sets (H.264 SPS/PPS, HEVC VPS/SPS/PPS) or AV1 Sequence Header OBU
/// from a compressed keyframe packet, normalized with 4-byte Annex-B start codes for H.264/HEVC.
pub fn extract_parameter_sets_from_packet(codec: VideoCodec, data: &[u8]) -> Vec<u8> {
    match codec {
        VideoCodec::H264 => {
            let mut out = Vec::new();
            let mut has_sps = false;
            let mut has_pps = false;
            for nalu in iter_annex_b_nalus(data) {
                if nalu.is_empty() {
                    continue;
                }
                let nal_type = nalu[0] & 0x1F;
                if nal_type == 7 || nal_type == 8 {
                    let trimmed = if nal_type == 7 {
                        has_sps = true;
                        trim_param_set_trailing_zeros(nalu, 4.min(nalu.len()))
                    } else {
                        has_pps = true;
                        trim_param_set_trailing_zeros(nalu, 2.min(nalu.len()))
                    };
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(trimmed);
                } else if matches!(nal_type, 1..=5) {
                    // Stop scanning once VCL slice data begins
                    break;
                }
            }
            if has_sps && has_pps {
                out
            } else {
                Vec::new()
            }
        }
        VideoCodec::Hevc => {
            let mut out = Vec::new();
            let mut has_vps = false;
            let mut has_sps = false;
            let mut has_pps = false;
            for nalu in iter_annex_b_nalus(data) {
                if nalu.len() < 2 {
                    continue;
                }
                let nal_type = (nalu[0] >> 1) & 0x3F;
                if matches!(nal_type, 32..=34) {
                    match nal_type {
                        32 => has_vps = true,
                        33 => has_sps = true,
                        34 => has_pps = true,
                        _ => {}
                    }
                    let trimmed = trim_param_set_trailing_zeros(nalu, 2);
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(trimmed);
                } else if nal_type <= 21 {
                    // Stop scanning once VCL slice data begins
                    break;
                }
            }
            if has_vps && has_sps && has_pps {
                out
            } else {
                Vec::new()
            }
        }
        VideoCodec::Av1 => {
            let mut pos = 0usize;
            for _ in 0..8 {
                if pos >= data.len() {
                    break;
                }
                let start = pos;
                let hdr = data[pos];
                let obu_type = (hdr >> 3) & 0x0F;
                let has_ext = (hdr & 0x04) != 0;
                let has_size = (hdr & 0x02) != 0;
                pos += 1;
                if has_ext {
                    pos += 1;
                }
                if !has_size || pos >= data.len() {
                    break;
                }
                let mut obu_size: usize = 0;
                let mut shift = 0u32;
                let mut ok_leb = false;
                while pos < data.len() && shift < 28 {
                    let b = data[pos];
                    pos += 1;
                    obu_size |= ((b & 0x7F) as usize) << shift;
                    if (b & 0x80) == 0 {
                        ok_leb = true;
                        break;
                    }
                    shift += 7;
                }
                if !ok_leb {
                    break;
                }
                let end = pos.saturating_add(obu_size);
                if end > data.len() {
                    break;
                }
                if obu_type == 1 {
                    return data[start..end].to_vec();
                }
                pos = end;
            }
            Vec::new()
        }
    }
}

/// Check whether a compressed packet already contains leading codec parameter sets.
pub fn packet_has_parameter_sets(codec: VideoCodec, data: &[u8]) -> bool {
    !extract_parameter_sets_from_packet(codec, data).is_empty()
}

/// Fast SWAR search for the next `0x01` byte in `data[p..]` (8 bytes per cycle).
#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn find_byte_01(data: &[u8], mut p: usize) -> Option<usize> {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGHS: u64 = 0x8080_8080_8080_8080;
    let len = data.len();
    while p + 8 <= len {
        let word = u64::from_ne_bytes(data[p..p + 8].try_into().unwrap());
        let x = word ^ ONES;
        let has = x.wrapping_sub(ONES) & !x & HIGHS;
        if has != 0 {
            #[cfg(target_endian = "little")]
            let idx = (has.trailing_zeros() / 8) as usize;
            #[cfg(target_endian = "big")]
            let idx = (has.leading_zeros() / 8) as usize;
            return Some(p + idx);
        }
        p += 8;
    }
    while p < len {
        if data[p] == 1 {
            return Some(p);
        }
        p += 1;
    }
    None
}

/// Find the next Annex-B start code (`00 00 01` or `00 00 00 01`) starting at or after `from`.
/// Returns `(start_code_pos, payload_start_pos)`.
#[inline]
fn find_annex_b_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let len = data.len();
    let mut p = from + 2;
    if p >= len {
        return None;
    }

    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::{
            __m128i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
            _mm_setzero_si128,
        };
        // SSE2 is baseline on all x86_64 CPUs. Testing `00 00 01` directly via bitmasks avoids
        // breaking out on every isolated `0x01` byte (~1 in 256 bytes in entropy data).
        unsafe {
            let zero = _mm_setzero_si128();
            let one = _mm_set1_epi8(1);
            let mut prev_z_hi: u32 =
                u32::from(data[p - 2] == 0) | (u32::from(data[p - 1] == 0) << 1);
            let ptr = data.as_ptr();
            while p + 16 <= len {
                let v = _mm_loadu_si128(ptr.add(p) as *const __m128i);
                let z = _mm_movemask_epi8(_mm_cmpeq_epi8(v, zero)) as u32;
                let o = _mm_movemask_epi8(_mm_cmpeq_epi8(v, one)) as u32;
                let z_ext = (z << 2) | prev_z_hi;
                let hits = o & (z_ext >> 1) & z_ext;
                if hits != 0 {
                    let one_pos = p + hits.trailing_zeros() as usize;
                    let sc_pos = if one_pos >= from + 3 && data[one_pos - 3] == 0 {
                        one_pos - 3
                    } else {
                        one_pos - 2
                    };
                    return Some((sc_pos, one_pos + 1));
                }
                prev_z_hi = z >> 14;
                p += 16;
            }
        }
        while p < len {
            if data[p] == 1 && data[p - 1] == 0 && data[p - 2] == 0 {
                let sc_pos = if p >= from + 3 && data[p - 3] == 0 {
                    p - 3
                } else {
                    p - 2
                };
                return Some((sc_pos, p + 1));
            }
            p += 1;
        }
        None
    }

    #[cfg(not(target_arch = "x86_64"))]
    {
        while p < len {
            let one_pos = find_byte_01(data, p)?;
            if data[one_pos - 1] == 0 && data[one_pos - 2] == 0 {
                let sc_pos = if one_pos >= from + 3 && data[one_pos - 3] == 0 {
                    one_pos - 3
                } else {
                    one_pos - 2
                };
                return Some((sc_pos, one_pos + 1));
            }
            p = one_pos + 1;
        }
        None
    }
}

/// Zero-allocation fast Annex-B NALU range visitor (`0x01`-anchored SWAR scan).
#[inline]
pub fn for_each_annex_b_nalu_range(data: &[u8], mut f: impl FnMut(usize, usize)) {
    let len = data.len();
    let Some((_, mut nalu_start)) = find_annex_b_start_code(data, 0) else {
        return;
    };
    while let Some((sc_pos, next_start)) = find_annex_b_start_code(data, nalu_start) {
        if sc_pos > nalu_start {
            f(nalu_start, sc_pos);
        }
        nalu_start = next_start;
    }
    if nalu_start < len {
        f(nalu_start, len);
    }
}

/// Iterate over Annex-B NAL units (payload without start code) in `data`.
pub fn iter_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::with_capacity(4);
    for_each_annex_b_nalu_range(data, |s, e| nalus.push(&data[s..e]));
    nalus
}

/// Fast O(1) bounded bitstream keyframe detector in case an encoder omits CleanPoint attribute.
/// Stops immediately at the first VCL slice NALU or after scanning the leading 2048 bytes
/// (SPS/PPS/VPS/SEI/IDR headers always precede slice entropy payload in Annex-B).
pub fn detect_idr_fallback(codec: VideoCodec, data: &[u8]) -> bool {
    if data.len() < 4 {
        return false;
    }
    let scan_end = data.len().min(2048);
    match codec {
        VideoCodec::H264 => {
            let mut i = 0usize;
            while i + 4 <= scan_end {
                if data[i] == 0 && data[i + 1] == 0 {
                    let nal_idx = if data[i + 2] == 1 {
                        i + 3
                    } else if i + 4 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                        i + 4
                    } else {
                        i += 1;
                        continue;
                    };
                    if nal_idx < data.len() {
                        let nal_type = data[nal_idx] & 0x1F;
                        if nal_type == 5 || nal_type == 7 {
                            return true;
                        }
                        // Non-IDR VCL slice (types 1..=4): this access unit is definitely not an IDR
                        if matches!(nal_type, 1..=4) {
                            return false;
                        }
                        i = nal_idx + 1;
                        continue;
                    }
                }
                i += 1;
            }
            false
        }
        VideoCodec::Hevc => {
            let mut i = 0usize;
            while i + 5 <= scan_end {
                if data[i] == 0 && data[i + 1] == 0 {
                    let nal_idx = if data[i + 2] == 1 {
                        i + 3
                    } else if i + 4 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                        i + 4
                    } else {
                        i += 1;
                        continue;
                    };
                    if nal_idx < data.len() {
                        let nal_type = (data[nal_idx] >> 1) & 0x3F;
                        // VPS=32, SPS=33, IDR_W_RADL=19, IDR_N_LP=20, CRA_NUT=21
                        if matches!(nal_type, 19..=21 | 32 | 33) {
                            return true;
                        }
                        // Non-IRAP VCL slice (0..=15): definitely not a keyframe
                        if nal_type <= 15 {
                            return false;
                        }
                        i = nal_idx + 1;
                        continue;
                    }
                }
                i += 1;
            }
            false
        }
        VideoCodec::Av1 => {
            let mut pos = 0usize;
            for _ in 0..6 {
                if pos >= data.len() {
                    break;
                }
                let hdr = data[pos];
                let obu_type = (hdr >> 3) & 0x0F;
                let has_ext = (hdr & 0x04) != 0;
                let has_size = (hdr & 0x02) != 0;
                if obu_type == 1 {
                    return true;
                }
                pos += 1;
                if has_ext {
                    pos += 1;
                }
                if !has_size || pos >= data.len() {
                    break;
                }
                let mut obu_size: usize = 0;
                let mut shift = 0u32;
                let mut ok_leb = false;
                while pos < data.len() && shift < 28 {
                    let b = data[pos];
                    pos += 1;
                    obu_size |= ((b & 0x7F) as usize) << shift;
                    if (b & 0x80) == 0 {
                        ok_leb = true;
                        break;
                    }
                    shift += 7;
                }
                if !ok_leb {
                    break;
                }
                pos = pos.saturating_add(obu_size);
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn av1_td_obu_followed_by_seq_header_detected() {
        let sample = [0x12u8, 0x00, 0x0A, 0x04, 0x00, 0x00, 0x00, 0x00];
        assert!(detect_idr_fallback(VideoCodec::Av1, &sample));
        let non_kf = [0x12u8, 0x00, 0x32, 0x04, 0x11, 0x22, 0x33, 0x44];
        assert!(!detect_idr_fallback(VideoCodec::Av1, &non_kf));
    }

    #[test]
    fn h264_and_hevc_idr_detector_stops_early_on_non_idr_slice() {
        // H.264 AUD + SPS -> true
        assert!(detect_idr_fallback(
            VideoCodec::H264,
            &[0, 0, 0, 1, 0x09, 0x10, 0, 0, 0, 1, 0x67, 0x42]
        ));
        // H.264 non-IDR P-slice (type=1 -> 0x41) followed by huge payload -> false immediately
        let mut p_frame = vec![0u8; 65536];
        p_frame[0..5].copy_from_slice(&[0, 0, 0, 1, 0x41]);
        // Even if random entropy bytes later mimic start code + IDR, early stop on VCL slice returns false!
        p_frame[2000..2005].copy_from_slice(&[0, 0, 0, 1, 0x65]);
        assert!(!detect_idr_fallback(VideoCodec::H264, &p_frame));

        // HEVC VPS (type 32 -> 0x40) -> true
        assert!(detect_idr_fallback(
            VideoCodec::Hevc,
            &[0, 0, 0, 1, 0x40, 0x01, 0x0C]
        ));
        // HEVC TRAIL_R (type 1 -> 0x02) -> false immediately
        assert!(!detect_idr_fallback(
            VideoCodec::Hevc,
            &[0, 0, 0, 1, 0x02, 0x01, 0, 0, 0, 1, 0x26, 0x01]
        ));
    }

    #[test]
    fn codec_fallback_chain_orders_properly() {
        assert_eq!(
            build_codec_chain(VideoCodec::Av1, true),
            vec![VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
        );
        assert_eq!(
            build_codec_chain(VideoCodec::Hevc, true),
            vec![VideoCodec::Hevc, VideoCodec::H264]
        );
        assert_eq!(build_codec_chain(VideoCodec::Hevc, false), vec![VideoCodec::Hevc]);
    }

    #[test]
    fn parameter_set_extraction_and_monotonic_pts_guard() {
        // H.264 AUD + SPS + PPS + IDR -> extracts normalized SPS+PPS only
        let h264_pkt = [
            0, 0, 0, 1, 0x09, 0x10,
            0, 0, 1, 0x67, 0x64, 0x00, 0x2A,
            0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
            0, 0, 0, 1, 0x65, 0x88, 0x84,
        ];
        let h264_seq = extract_parameter_sets_from_packet(VideoCodec::H264, &h264_pkt);
        assert_eq!(
            h264_seq,
            vec![0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80]
        );
        assert!(packet_has_parameter_sets(VideoCodec::H264, &h264_pkt));
        assert!(!packet_has_parameter_sets(VideoCodec::H264, &[0, 0, 0, 1, 0x65, 0x88]));

        // HEVC VPS + SPS + PPS + IDR
        let hevc_pkt = [
            0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01,
            0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01,
            0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x72,
            0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x01,
        ];
        let hevc_seq = extract_parameter_sets_from_packet(VideoCodec::Hevc, &hevc_pkt);
        assert_eq!(hevc_seq.len(), 24);
        assert!(packet_has_parameter_sets(VideoCodec::Hevc, &hevc_pkt));

        // AV1 TD OBU + SeqHdr OBU + Frame OBU
        let av1_pkt = [0x12, 0x00, 0x0A, 0x04, 0x01, 0x02, 0x03, 0x04, 0x32, 0x02, 0xAA, 0xBB];
        let av1_seq = extract_parameter_sets_from_packet(VideoCodec::Av1, &av1_pkt);
        assert_eq!(av1_seq, vec![0x0A, 0x04, 0x01, 0x02, 0x03, 0x04]);

        // OutputStreamState never lets missing/zero MFT PTS regress backwards
        let mut st = OutputStreamState::new(false);
        st.note_input_pts(100_000);
        st.note_input_pts(266_666);
        st.note_input_pts(433_333);
        assert_eq!(st.resolve_output_pts(Some(100_000), 166_666), 100_000);
        assert_eq!(st.resolve_output_pts(None, 166_666), 266_666);
        assert_eq!(st.resolve_output_pts(Some(0), 166_666), 433_333);

        // Internal MFT drop guard: if MFT drops input frame(s) and emits a later PTS,
        // pending_pts drains all entries <= chosen so a subsequent None does NOT drift behind!
        let mut st_drop = OutputStreamState::new(false);
        st_drop.note_input_pts(100_000);
        st_drop.note_input_pts(266_666); // dropped internally by MFT
        st_drop.note_input_pts(433_333);
        st_drop.note_input_pts(600_000);
        assert_eq!(st_drop.resolve_output_pts(Some(100_000), 166_666), 100_000);
        assert_eq!(st_drop.resolve_output_pts(Some(433_333), 166_666), 433_333);
        assert_eq!(
            st_drop.resolve_output_pts(None, 166_666),
            600_000,
            "After MFT internal drop, next None PTS must resolve to 600_000 without drift"
        );
        assert!(st_drop.pending_pts.is_empty());

        // Internal MFT drop + sub-ms 90kHz rounding jitter (MFT emits 433_222 vs queued 433_333)
        // AND negative MFT PTS guard on frame 0
        let mut st_jitter = OutputStreamState::new(false);
        st_jitter.note_input_pts(100_000);
        st_jitter.note_input_pts(266_667); // dropped internally by MFT
        st_jitter.note_input_pts(433_333);
        st_jitter.note_input_pts(600_000);
        assert_eq!(st_jitter.resolve_output_pts(Some(-500), 166_667), 100_000);
        assert_eq!(st_jitter.resolve_output_pts(Some(433_222), 166_667), 433_222);
        assert_eq!(
            st_jitter.resolve_output_pts(None, 166_667),
            600_000,
            "Sub-ms MFT rounding after drop must still drain 433_333 and advance to 600_000"
        );
        assert!(st_jitter.pending_pts.is_empty());

        // SWAR Annex-B scanner & trailing_zero_8bits trimming edge cases
        let padded_h264 = [
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0x00, 0x00, // SPS with trailing zero padding
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80, 0x00, // PPS with trailing zero padding
            0, 0, 1, 0x65, 0x01, 0x00, 0x01, 0x88, // 3-byte SC + embedded 0x01 inside slice
        ];
        let padded_seq = extract_parameter_sets_from_packet(VideoCodec::H264, &padded_h264);
        assert_eq!(
            padded_seq,
            vec![0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80]
        );
        let nalus = iter_annex_b_nalus(&padded_h264);
        assert_eq!(nalus.len(), 3);
        assert_eq!(nalus[2], &[0x65, 0x01, 0x00, 0x01, 0x88]);
        assert!(iter_annex_b_nalus(&vec![0u8; 4096]).is_empty());

        // Boundary-straddling Annex-B start codes across every 16-byte SIMD alignment (0..36)
        for offset in 0..36usize {
            for sc in [&[0u8, 0, 1][..], &[0u8, 0, 0, 1][..]] {
                let mut buf = vec![0x55u8; offset + sc.len() + 24];
                // Inject false positives before the real start code
                if offset >= 4 {
                    buf[offset - 4..offset - 1].copy_from_slice(&[0x00, 0x00, 0x03]);
                }
                buf[offset..offset + sc.len()].copy_from_slice(sc);
                buf[offset + sc.len()] = 0x65;
                let got = iter_annex_b_nalus(&buf);
                assert_eq!(got.len(), 1, "offset={} sc_len={}", offset, sc.len());
                assert_eq!(got[0][0], 0x65);
                assert_eq!(got[0].len(), 24);
            }
        }

        // Differential test against naive scalar reference covering:
        // - trailing zero padding right at a 16-byte SIMD boundary followed immediately by 0x01 in the tail loop
        // - short buffers (0..40 bytes), multiple start codes per 16-byte chunk, 3/4/5+ zero runs
        fn naive_annex_b_ranges(data: &[u8]) -> Vec<(usize, usize)> {
            fn next_sc(data: &[u8], from: usize) -> Option<(usize, usize)> {
                let mut p = from + 2;
                while p < data.len() {
                    if data[p] == 1 && data[p - 1] == 0 && data[p - 2] == 0 {
                        let sc = if p >= from + 3 && data[p - 3] == 0 {
                            p - 3
                        } else {
                            p - 2
                        };
                        return Some((sc, p + 1));
                    }
                    p += 1;
                }
                None
            }
            let mut out = Vec::new();
            let Some((_, mut start)) = next_sc(data, 0) else {
                return out;
            };
            while let Some((sc, next)) = next_sc(data, start) {
                if sc > start {
                    out.push((start, sc));
                }
                start = next;
            }
            if start < data.len() {
                out.push((start, data.len()));
            }
            out
        }

        let check_equiv = |buf: &[u8], label: &str| {
            let mut fast = Vec::new();
            for_each_annex_b_nalu_range(buf, |s, e| fast.push((s, e)));
            let expected = naive_annex_b_ranges(buf);
            assert_eq!(fast, expected, "Annex-B mismatch on {}", label);
        };

        // Explicit 16-byte boundary trailing zeros + 0x01 in tail loop (len - p < 16)
        for total_len in 18..40usize {
            for one_pos in (total_len.saturating_sub(16))..total_len {
                for zeros_before in 1..=5usize {
                    if one_pos < zeros_before + 4 {
                        continue;
                    }
                    let mut buf = vec![0x77u8; total_len];
                    buf[0..4].copy_from_slice(&[0, 0, 0, 1]);
                    buf[4] = 0x67;
                    for z in 1..=zeros_before {
                        buf[one_pos - z] = 0;
                    }
                    buf[one_pos] = 1;
                    check_equiv(
                        &buf,
                        &format!("tail len={} one={} zeros={}", total_len, one_pos, zeros_before),
                    );
                }
            }
        }

        // Dense packed start codes + isolated 0x00/0x01/0x03 bytes inside single & multi 16-byte chunks
        let mut lcg: u32 = 0xDEAD_BEEF;
        for case_len in 0..80usize {
            let mut buf = vec![0u8; case_len];
            for b in &mut buf {
                lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
                *b = match (lcg >> 24) % 6 {
                    0 | 1 | 2 => 0x00,
                    3 => 0x01,
                    4 => 0x03,
                    _ => 0x65,
                };
            }
            check_equiv(&buf, &format!("fuzz len={}", case_len));
        }
    }

    #[test]
    fn effective_bitrate_cap_and_pool_headroom_invariants() {
        // AMD CBR > 100 Mbps caps cleanly to 100 Mbps; AMD VBR/Quality & NVIDIA/Intel CBR stay uncapped
        assert_eq!(
            effective_video_bitrate_bps(150_000_000, RateControlMode::Cbr, GpuVendor::Amd),
            100_000_000
        );
        assert_eq!(
            effective_video_bitrate_bps(80_000_000, RateControlMode::Cbr, GpuVendor::Amd),
            80_000_000
        );
        assert_eq!(
            effective_video_bitrate_bps(150_000_000, RateControlMode::Vbr, GpuVendor::Amd),
            150_000_000
        );
        assert_eq!(
            effective_video_bitrate_bps(150_000_000, RateControlMode::Cbr, GpuVendor::Nvidia),
            150_000_000
        );
        assert_eq!(
            effective_video_bitrate_bps(150_000_000, RateControlMode::Cbr, GpuVendor::Intel),
            150_000_000
        );

        // NV12 pool always maintains >=3 slots of headroom beyond the bounded encoder queue
        for fps in [30u32, 60, 90, 120, 144, 240] {
            let pool = crate::capture::nv12_pool_size_for_fps(fps);
            let q = encoder_queue_depth_for_fps(fps);
            assert!(
                pool >= q + 3,
                "fps={}: pool ({}) must exceed encoder queue ({}) by at least 3 slots",
                fps,
                pool,
                q
            );
        }
    }

    #[test]
    fn mft_watchdog_handles_dpb_lull_pause_vfr_keepalive_and_true_stalls() {
        let wd = MftWatchdog::new();

        // 1. Normal 1-frame DPB latency across a 6s capture lull (e.g. minimized WGC window)
        // must NOT false-trigger during the lull OR immediately upon resuming submission!
        wd.note_submit_at(1_000);
        wd.note_submit_at(1_016);
        wd.note_output_at(1_018); // 1 frame remains in encoder DPB (sub=2, em=1)
        assert!(!wd.is_stalled_at(3_000, 5_000));
        assert!(!wd.is_stalled_at(6_500, 5_000)); // lull > 2s -> not stalled
        wd.note_submit_at(7_000); // resume after 6s lull resets pending clock
        assert!(!wd.is_stalled_at(7_016, 5_000));
        wd.note_output_at(7_020);
        wd.note_output_at(7_021);

        // 2. Idle VFR 2 fps keepalives (500ms interval) with normal output never stall
        for step in 0..20u64 {
            let t = 8_000 + step * 500;
            wd.note_submit_at(t);
            wd.note_output_at(t + 8);
            assert!(!wd.is_stalled_at(t + 100, 5_000));
        }

        // 3. Pause / resume resets cleanly
        wd.note_submit_at(20_000);
        wd.reset_activity();
        assert!(!wd.is_stalled_at(30_000, 5_000));
        wd.note_submit_at(30_000);
        assert!(!wd.is_stalled_at(30_016, 5_000));
        wd.note_output_at(30_020);

        // 4. Frame-0 MFT hang while 500ms keepalives keep arriving triggers reliably at 5.0s
        let wd_hang0 = MftWatchdog::new();
        for step in 0..10u64 {
            let t = 100 + step * 500;
            wd_hang0.note_submit_at(t);
            assert!(!wd_hang0.is_stalled_at(t, 5_000));
        }
        wd_hang0.note_submit_at(5_100);
        assert!(wd_hang0.is_stalled_at(5_100, 5_000));

        // 5. Mid-stream hang where bounded channel stays full past 10s still triggers reliably
        let wd_full = MftWatchdog::new();
        wd_full.note_submit_at(1_000);
        wd_full.note_output_at(1_010);
        wd_full.note_submit_at(1_016);
        for t in (1_032..=12_000).step_by(500) {
            wd_full.note_submit_full_at(t);
        }
        assert!(wd_full.is_stalled_at(6_016, 5_000));
        assert!(wd_full.is_stalled_at(12_000, 5_000));
    }
}
