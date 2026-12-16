use crate::capture::TrackedNv12Frame;
use crate::compat::{self, GpuVendor};
use crate::config::{EncoderPreference, RateControlMode, VideoCodec};
use crate::diag;
use crate::ring_buffer::{EncodedVideoPacket, ReplayRingBuffer};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use windows::core::{implement, Interface, GUID, VARIANT};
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
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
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
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES,
    MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC_UNLOCK, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MFSampleExtension_CleanPoint,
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
        unsafe {
            if !pdwflags.is_null() {
                *pdwflags = 0;
            }
            if !pdwqueue.is_null() {
                *pdwqueue = 0;
            }
        }
        Ok(())
    }

    fn Invoke(&self, _pasyncresult: Option<&IMFAsyncResult>) -> windows::core::Result<()> {
        self.release_once();
        Ok(())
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
        let (tx, rx) = mpsc::sync_channel::<GpuVideoFrame>(4);
        let (init_tx, init_rx) = mpsc::channel::<Result<EncoderActiveInfo, String>>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let force_keyframe_flag = Arc::new(AtomicBool::new(false));
        let flush_flag = Arc::new(AtomicBool::new(false));

        let stop_clone = stop_flag.clone();
        let fk_clone = force_keyframe_flag.clone();
        let flush_clone = flush_flag.clone();
        let send_mgr = SendCom::new(dxgi_manager);
        let send_dev = SendCom::new(d3d_device);
        let send_ctx = SendCom::new(d3d_context);

        let worker = thread::Builder::new()
            .name("video_enc".to_string())
            .spawn(move || {
                unsafe {
                    let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
                    let manager = send_mgr.into_interface();
                    let dev = send_dev.into_interface();
                    let ctx = send_ctx.into_interface();

                    match init_best_mft(&manager, &opts) {
                        Ok(inited) => {
                            if let Ok(mut rb) = ring.lock() {
                                rb.meta.codec = inited.info.codec;
                                if !inited.seq_hdr.is_empty() {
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
                                    rx,
                                    &stop_clone,
                                    &fk_clone,
                                    &flush_clone,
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
                                    rx,
                                    &stop_clone,
                                    &fk_clone,
                                    &flush_clone,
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
                }
            })
            .map_err(|e| format!("Spawn video encoder thread: {}", e))?;

        match init_rx.recv() {
            Ok(Ok(active_info)) => Ok(Self {
                tx: Some(tx),
                stop_flag,
                force_keyframe_flag,
                flush_flag,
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

    pub fn submit_frame(&self, frame: GpuVideoFrame) -> bool {
        if let Some(ref tx) = self.tx {
            match tx.try_send(frame) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => false,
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
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.tx.take();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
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

        match configure_mft(&mft, Some(dxgi_manager), codec, subtype, opts) {
            Ok(seq_hdr) => {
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
                        opts.bitrate_bps / 1_000_000,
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

        match configure_mft(&mft, None, codec, subtype, opts) {
            Ok(seq_hdr) => {
                diag::log_info(
                    "video_enc",
                    &format!(
                        "Initialized Software CPU MFT '{}' ({:?} {}x{}@{}fps {}Mbps)",
                        friendly_name,
                        codec,
                        opts.width,
                        opts.height,
                        opts.fps,
                        opts.bitrate_bps / 1_000_000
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

unsafe fn configure_mft(
    mft: &IMFTransform,
    dxgi_manager: Option<&IMFDXGIDeviceManager>,
    codec: VideoCodec,
    subtype: GUID,
    opts: &EncoderStartOptions,
) -> Result<Vec<u8>, String> {
    if let Some(mgr) = dxgi_manager {
        if let Ok(attrs) = mft.GetAttributes() {
            let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
        }
        mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)
            .map_err(|e| format!("MFT_MESSAGE_SET_D3D_MANAGER: {}", e))?;
    }

    if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
        match opts.rate_control {
            RateControlMode::Cbr => {
                let v = VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32);
                let _ = codec_api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &v);
            }
            RateControlMode::Quality => {
                let v = VARIANT::from(eAVEncCommonRateControlMode_Quality.0 as u32);
                if codec_api
                    .SetValue(&CODECAPI_AVEncCommonRateControlMode, &v)
                    .is_ok()
                {
                    let q_val = ((opts.bitrate_bps / 1_000_000).clamp(10, 100) * 65 / 100 + 30)
                        .clamp(55, 95);
                    let v_q = VARIANT::from(q_val);
                    let _ = codec_api.SetValue(&CODECAPI_AVEncCommonQuality, &v_q);
                } else {
                    let v_vbr =
                        VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32);
                    let _ = codec_api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &v_vbr);
                }
            }
            RateControlMode::Vbr => {
                let v_rc = VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32);
                if codec_api
                    .SetValue(&CODECAPI_AVEncCommonRateControlMode, &v_rc)
                    .is_err()
                {
                    let v_cbr = VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32);
                    let _ = codec_api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &v_cbr);
                }
            }
        }
        let v_br = VARIANT::from(opts.bitrate_bps);
        let _ = codec_api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &v_br);
        let v_max_br = VARIANT::from((opts.bitrate_bps as u64 * 5 / 4).min(u32::MAX as u64) as u32);
        let _ = codec_api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &v_max_br);
        // 1.0s VBV buffer size in bytes prevents extreme multi-MB single-IDR spikes during playback/seeking
        let vbv_bytes = (opts.bitrate_bps / 8).max(256 * 1024);
        let v_vbv = VARIANT::from(vbv_bytes);
        let _ = codec_api.SetValue(&CODECAPI_AVEncCommonBufferSize, &v_vbv);

        let gop_frames = (opts.fps * opts.gop_sec.max(1)).max(15);
        let v_gop = VARIANT::from(gop_frames);
        let _ = codec_api.SetValue(&CODECAPI_AVEncMPVGOPSize, &v_gop);

        // Minimize VCN / NVENC / QSV silicon load: Speed preset, 0 B-frames, Real-Time + Low-Latency
        let v_speed = VARIANT::from(0u32);
        let qvs_ok = codec_api
            .SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &v_speed)
            .is_ok();
        let v_bframes = VARIANT::from(0u32);
        let bf_ok = codec_api
            .SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &v_bframes)
            .is_ok();
        let v_rt = VARIANT::from(true);
        let rt_ok = codec_api
            .SetValue(&CODECAPI_AVEncCommonRealTime, &v_rt)
            .is_ok();
        // Note: Do NOT set CODECAPI_AVEncCommonLowLatency here — AMD H.264 MFT interprets it as
        // intra-refresh / non-IDR mode that breaks standard MP4 decoding. CODECAPI_AVLowLatencyMode
        // + MF_LOW_LATENCY works cleanly across AMD H.264/HEVC/AV1, NVENC, QSV, and SW MFTs.
        let v_ll = VARIANT::from(true);
        let llm_ok = codec_api
            .SetValue(&CODECAPI_AVLowLatencyMode, &v_ll)
            .is_ok();
        diag::log_info(
            "video_enc",
            &format!(
                "ICodecAPI low-overhead hints: speed={} bframes0={} realtime={} lowlat_mode={}",
                qvs_ok, bf_ok, rt_ok, llm_ok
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
            .SetUINT32(&MF_MT_AVG_BITRATE, opts.bitrate_bps)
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
        if let Some(p) = prof {
            let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, p);
        }

        match mft.SetOutputType(0, &out_type, 0) {
            Ok(()) => {
                out_set_ok = true;
                break;
            }
            Err(e) => {
                last_out_err = format!(
                    "SetOutputType({:?} {}x{}@{} prof={:?}): {}",
                    codec, opts.width, opts.height, opts.fps, prof, e
                );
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

    Ok(seq_hdr)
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

#[allow(clippy::too_many_arguments)]
unsafe fn run_async_hw_encoder_loop(
    mft: &IMFTransform,
    width: u32,
    height: u32,
    default_frame_dur_100ns: i64,
    codec: VideoCodec,
    rx: Receiver<GpuVideoFrame>,
    stop: &AtomicBool,
    force_keyframe: &AtomicBool,
    flush_req: &AtomicBool,
    ring: &Arc<Mutex<ReplayRingBuffer>>,
) {
    let Ok(event_gen) = mft.cast::<IMFMediaEventGenerator>() else {
        return;
    };
    let codec_api_opt = mft.cast::<ICodecAPI>().ok();

    let mut draining = false;
    let mut frames_submitted: u64 = 0;
    let mut pending_sample: Option<IMFSample> = None;
    let mut cached_nv12_len: Option<u32> = None;
    let mut proven_clean_point = false;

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
            break;
        };
        let Ok(ev_type) = event.GetType() else {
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

            if let Some(sample) = pending_sample.take() {
                if force_keyframe.swap(false, Ordering::AcqRel) {
                    if let Some(ref capi) = codec_api_opt {
                        let v_one = VARIANT::from(1u32);
                        let _ = capi.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &v_one);
                    }
                }
                if mft.ProcessInput(0, &sample, 0).is_ok() {
                    frames_submitted += 1;
                }
                continue;
            }

            match rx.recv() {
                Ok(frame) => {
                    let flushed = flush_req.swap(false, Ordering::AcqRel);
                    if flushed {
                        let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                        let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
                        frames_submitted = 0;
                    }
                    if force_keyframe.swap(false, Ordering::AcqRel) {
                        if let Some(ref capi) = codec_api_opt {
                            let v_one = VARIANT::from(1u32);
                            let _ = capi.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &v_one);
                        }
                    }
                    if let Ok(sample) =
                        make_dxgi_tracked_sample(frame, width, height, &mut cached_nv12_len)
                    {
                        match mft.ProcessInput(0, &sample, 0) {
                            Ok(()) => {
                                frames_submitted += 1;
                            }
                            Err(e) if flushed && e.code() == MF_E_NOTACCEPTING => {
                                pending_sample = Some(sample);
                                force_keyframe.store(true, Ordering::Release);
                            }
                            Err(_) => {}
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
            drain_one_output(
                mft,
                codec,
                default_frame_dur_100ns,
                provides_samples,
                &cached_out_sample,
                ring,
                &mut proven_clean_point,
            );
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
    rx: Receiver<GpuVideoFrame>,
    stop: &AtomicBool,
    force_keyframe: &AtomicBool,
    flush_req: &AtomicBool,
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
        return;
    }
    let Some(staging) = staging_opt else {
        return;
    };

    let nv12_bytes = width * height * 3 / 2;
    let Ok(in_buf) = MFCreateMemoryBuffer(nv12_bytes) else {
        return;
    };
    let Ok(in_sample) = MFCreateSample() else {
        return;
    };
    if in_sample.AddBuffer(&in_buf).is_err() {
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

    let mut proven_clean_point = false;

    while let Ok(frame) = rx.recv() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if flush_req.swap(false, Ordering::AcqRel) {
            let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        if force_keyframe.swap(false, Ordering::AcqRel) {
            if let Some(ref capi) = codec_api_opt {
                let v_one = VARIANT::from(1u32);
                let _ = capi.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &v_one);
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
                    &mut proven_clean_point,
                ) {}
                mft.ProcessInput(0, &in_sample, 0).is_ok()
            }
            Err(_) => false,
        };
        if input_accepted {
            // Drain all available output packets synchronously
            while drain_one_output(
                mft,
                codec,
                default_frame_dur_100ns,
                provides_samples,
                &cached_out_sample,
                ring,
                &mut proven_clean_point,
            ) {}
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
            &mut proven_clean_point,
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
    proven_clean_point: &mut bool,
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
                let mut produced = false;
                if let Some(sample) = out_sample {
                    if let Ok(mbuf) = sample.ConvertToContiguousBuffer() {
                        let mut ptr = std::ptr::null_mut();
                        let mut cur_len = 0u32;
                        if mbuf.Lock(&mut ptr, None, Some(&mut cur_len)).is_ok() {
                            if !ptr.is_null() && cur_len > 0 {
                                let bytes: Arc<[u8]> =
                                    Arc::from(std::slice::from_raw_parts(ptr, cur_len as usize));
                                let pts = sample.GetSampleTime().unwrap_or(0);
                                let dur = sample
                                    .GetSampleDuration()
                                    .unwrap_or(default_frame_dur_100ns);
                                let clean_pt = sample
                                    .GetUINT32(&MFSampleExtension_CleanPoint)
                                    .unwrap_or(0)
                                    != 0;
                                if clean_pt {
                                    *proven_clean_point = true;
                                }
                                // Once an encoder has proven it sets MFSampleExtension_CleanPoint,
                                // skip bitstream scanning on non-cleanpoint P-frames (zero CPU cost!).
                                let is_keyframe = clean_pt
                                    || (!*proven_clean_point && detect_idr_fallback(codec, &bytes));

                                if let Ok(mut rb) = ring.lock() {
                                    rb.push_video(EncodedVideoPacket {
                                        data: bytes,
                                        pts_100ns: pts,
                                        duration_100ns: dur,
                                        is_keyframe,
                                    });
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
                        if let Ok(mut rb) = ring.lock() {
                            rb.update_video_seq_header(seq);
                        }
                    }
                    continue;
                }
                return false;
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return false,
            Err(_) => return false,
        }
    }
    false
}

/// Fast O(1) bounded bitstream keyframe detector in case an encoder omits CleanPoint attribute.
/// Stops immediately at the first VCL slice NALU or after scanning the leading 512 bytes
/// (SPS/PPS/VPS/IDR headers always precede slice entropy payload in Annex-B).
pub fn detect_idr_fallback(codec: VideoCodec, data: &[u8]) -> bool {
    if data.len() < 4 {
        return false;
    }
    let scan_end = data.len().min(512);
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
}
