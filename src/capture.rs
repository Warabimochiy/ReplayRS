use crate::compat::{self, GpuVendor};
use crate::diag;
use crate::wgc_capture::WgcCapture;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Foundation::{E_ACCESSDENIED, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_YCbCrA,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIOutput1, IDXGIOutput5, IDXGIOutput6,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED,
    DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_MOVE_RECT,
};
use windows::Win32::Media::MediaFoundation::{IMFDXGIDeviceManager, MFCreateDXGIDeviceManager};

pub fn nv12_pool_size_for_fps(fps: u32) -> usize {
    if fps > 60 {
        12
    } else {
        8
    }
}

/// Lease tracking an active reader (async HW MFT sample) on a GPU NV12 pool texture.
/// Prevents `VideoProcessorBlt` from overwriting a surface while the HW encoder is still reading it.
pub struct SlotLease(Option<Arc<AtomicU32>>);

impl SlotLease {
    pub fn acquire(counter: &Arc<AtomicU32>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(Some(Arc::clone(counter)))
    }

    /// Transfer ownership of the active-reader counter into a lock-free async COM callback.
    pub fn into_raw_counter(mut self) -> Arc<AtomicU32> {
        self.0.take().expect("SlotLease already consumed")
    }
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        if let Some(c) = self.0.take() {
            c.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameFreshness {
    /// Active / full screen update (games, video, scrolling, window motion) -> full target FPS
    Full,
    /// Tiny localized desktop UI update (< 2% of captured area, e.g. spinner/caret/clock) -> 5 fps
    Minor,
    /// No pixel change (timeout, cursor-only, or outside cropped region) -> 1 fps keepalive
    Static,
}

pub struct TrackedNv12Frame {
    pub texture: ID3D11Texture2D,
    pub lease: SlotLease,
    pub freshness: FrameFreshness,
}

#[derive(Debug, Clone)]
pub enum CaptureError {
    Transient(String),
    DeviceLost(String),
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureError::Transient(s) | CaptureError::DeviceLost(s) => write!(f, "{}", s),
        }
    }
}

/// RAII guard guaranteeing `IDXGIOutputDuplication::ReleaseFrame` runs on every return/error path.
struct DxgiFrameGuard<'a> {
    dup: &'a IDXGIOutputDuplication,
}

impl<'a> Drop for DxgiFrameGuard<'a> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.dup.ReleaseFrame();
        }
    }
}

pub fn studio_black_ycbcr() -> D3D11_VIDEO_COLOR {
    D3D11_VIDEO_COLOR {
        Anonymous: D3D11_VIDEO_COLOR_0 {
            YCbCr: D3D11_VIDEO_COLOR_YCbCrA {
                Y: 16.0 / 255.0,
                Cb: 0.5,
                Cr: 0.5,
                A: 1.0,
            },
        },
    }
}

pub fn compute_aspect_fit_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> RECT {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return RECT {
            left: 0,
            top: 0,
            right: dst_w as i32,
            bottom: dst_h as i32,
        };
    }
    let scale = (dst_w as f64 / src_w as f64).min(dst_h as f64 / src_h as f64);
    let fit_w = ((src_w as f64 * scale).round() as i32).clamp(2, dst_w as i32);
    let fit_h = ((src_h as f64 * scale).round() as i32).clamp(2, dst_h as i32);
    let left = ((dst_w as i32 - fit_w) / 2) & !1;
    let top = ((dst_h as i32 - fit_h) / 2) & !1;
    RECT {
        left,
        top,
        right: (left + fit_w).min(dst_w as i32),
        bottom: (top + fit_h).min(dst_h as i32),
    }
}

pub fn clamp_crop_rect(crop: Option<RECT>, surf_w: u32, surf_h: u32) -> RECT {
    let sw = surf_w.max(2) as i32;
    let sh = surf_h.max(2) as i32;
    match crop {
        Some(r) => {
            let l = r.left.clamp(0, (sw - 2).max(0));
            let t = r.top.clamp(0, (sh - 2).max(0));
            let right = r.right.clamp(l + 2, sw);
            let bottom = r.bottom.clamp(t + 2, sh);
            RECT {
                left: l,
                top: t,
                right,
                bottom,
            }
        }
        None => RECT {
            left: 0,
            top: 0,
            right: sw,
            bottom: sh,
        },
    }
}

/// Configure HDR -> SDR hardware tone mapping via `ID3D11VideoContext1` when the captured surface
/// is 16-bit scRGB float or 10-bit PQ HDR. Safely ignored on drivers without `ID3D11VideoContext1`.
pub unsafe fn apply_vp_input_colorspace(
    video_context: &ID3D11VideoContext,
    vp: &ID3D11VideoProcessor,
    src_format: DXGI_FORMAT,
    hdr_tonemap: bool,
) {
    let Ok(vc1) = video_context.cast::<ID3D11VideoContext1>() else {
        return;
    };
    let in_cs = if hdr_tonemap && src_format == DXGI_FORMAT_R16G16B16A16_FLOAT {
        DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
    } else if hdr_tonemap && src_format == DXGI_FORMAT_R10G10B10A2_UNORM {
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
    } else {
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
    };
    vc1.VideoProcessorSetStreamColorSpace1(vp, 0, in_cs);
    vc1.VideoProcessorSetOutputColorSpace1(vp, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
}

pub enum CaptureSource {
    Dxgi(GpuCapture),
    Wgc(WgcCapture),
}

impl CaptureSource {
    pub fn dxgi_manager(&self) -> IMFDXGIDeviceManager {
        match self {
            CaptureSource::Dxgi(c) => c.dxgi_manager.clone(),
            CaptureSource::Wgc(c) => c.dxgi_manager.clone(),
        }
    }

    pub fn d3d_device_and_context(&self) -> (ID3D11Device, ID3D11DeviceContext) {
        match self {
            CaptureSource::Dxgi(c) => (c.device.clone(), c.context.clone()),
            CaptureSource::Wgc(c) => (c.device.clone(), c.context.clone()),
        }
    }

    pub fn adapter_vendor(&self) -> GpuVendor {
        match self {
            CaptureSource::Dxgi(c) => c.adapter_vendor,
            CaptureSource::Wgc(c) => c.adapter_vendor,
        }
    }

    pub fn backend_label(&self) -> &'static str {
        match self {
            CaptureSource::Dxgi(_) => "DXGI Desktop Duplication",
            CaptureSource::Wgc(c) => c.backend_label(),
        }
    }

    pub fn capture_nv12(
        &mut self,
        timeout_ms: u32,
        skip_minor_copy: bool,
    ) -> Result<Option<TrackedNv12Frame>, CaptureError> {
        match self {
            CaptureSource::Dxgi(c) => c.capture_nv12(timeout_ms, skip_minor_copy),
            CaptureSource::Wgc(c) => c.capture_nv12(),
        }
    }

    pub fn target_app_name(&self) -> Option<String> {
        match self {
            CaptureSource::Dxgi(_) => None,
            CaptureSource::Wgc(c) => c.active_app_name(),
        }
    }

    pub fn wgc_native_size_mismatch(&self, current_w: u32, current_h: u32) -> Option<(u32, u32)> {
        match self {
            CaptureSource::Dxgi(_) => None,
            CaptureSource::Wgc(c) => c.native_size_if_changed(current_w, current_h),
        }
    }
}

pub struct GpuCapture {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub dxgi_manager: IMFDXGIDeviceManager,
    pub adapter_vendor: GpuVendor,
    pub src_width: u32,
    pub src_height: u32,
    pub dst_width: u32,
    pub dst_height: u32,
    fps: u32,
    hdr_tonemap: bool,
    vp_max_in_w: u32,
    vp_max_in_h: u32,
    crop_rect: Option<RECT>,

    output1: IDXGIOutput1,
    duplication: Option<IDXGIOutputDuplication>,
    last_dup_retry: Instant,

    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    vp_enum: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,

    // Cached desktop copy texture & input view (recreated if format/size changes)
    desktop_copy: Option<ID3D11Texture2D>,
    desktop_copy_fmt: DXGI_FORMAT,
    desktop_input_view: Option<ID3D11VideoProcessorInputView>,

    // Adaptive GPU NV12 pool with active reader tracking for race-free zero-copy HW encoding
    nv12_pool: Vec<ID3D11Texture2D>,
    nv12_out_views: Vec<ID3D11VideoProcessorOutputView>,
    nv12_readers: Vec<Arc<AtomicU32>>,
    pool_cursor: usize,
    last_valid_idx: usize,
    has_valid_frame: bool,
}

impl GpuCapture {
    pub fn new(
        adapter_index: u32,
        output_index: u32,
        crop_rect: Option<RECT>,
        dst_width: u32,
        dst_height: u32,
        fps: u32,
        hdr_tonemap: bool,
    ) -> Result<Self, String> {
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1: {}", e))?;
            let adapter1 = factory
                .EnumAdapters1(adapter_index)
                .map_err(|e| format!("EnumAdapters1({}): {}", adapter_index, e))?;
            let adapter_vendor = compat::detect_adapter_vendor(adapter_index);
            let adapter: IDXGIAdapter = adapter1
                .cast()
                .map_err(|e| format!("Cast IDXGIAdapter: {}", e))?;
            let output = adapter1
                .EnumOutputs(output_index)
                .map_err(|e| format!("EnumOutputs({}): {}", output_index, e))?;
            let desc = output
                .GetDesc()
                .map_err(|e| format!("Output GetDesc: {}", e))?;
            let src_width =
                (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).unsigned_abs();
            let src_height =
                (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).unsigned_abs();
            let output1: IDXGIOutput1 = output
                .cast()
                .map_err(|e| format!("Cast IDXGIOutput1: {}", e))?;

            let feature_levels = [
                D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_10_0,
            ];
            let mut device = None;
            let mut context = None;
            let flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
            if D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .is_err()
            {
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| format!("D3D11CreateDevice: {}", e))?;
            }

            let device = device.ok_or("D3D11CreateDevice returned null device")?;
            let context = context.ok_or("D3D11CreateDevice returned null context")?;

            let mt: ID3D11Multithread = device
                .cast()
                .map_err(|e| format!("Cast ID3D11Multithread: {}", e))?;
            let _ = mt.SetMultithreadProtected(true);

            let mut reset_token = 0u32;
            let mut dxgi_manager = None;
            MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_manager)
                .map_err(|e| format!("MFCreateDXGIDeviceManager: {}", e))?;
            let dxgi_manager = dxgi_manager.ok_or("MFCreateDXGIDeviceManager null")?;
            dxgi_manager
                .ResetDevice(&device, reset_token)
                .map_err(|e| format!("ResetDevice: {}", e))?;

            let video_device: ID3D11VideoDevice = device
                .cast()
                .map_err(|e| format!("Cast ID3D11VideoDevice: {}", e))?;
            let video_context: ID3D11VideoContext = context
                .cast()
                .map_err(|e| format!("Cast ID3D11VideoContext: {}", e))?;

            let (vp_enum, vp) = create_video_processor(
                &video_device,
                &video_context,
                src_width,
                src_height,
                dst_width,
                dst_height,
                fps,
            )?;

            let src_rect = clamp_crop_rect(crop_rect, src_width, src_height);
            let crop_w = (src_rect.right - src_rect.left).unsigned_abs();
            let crop_h = (src_rect.bottom - src_rect.top).unsigned_abs();
            let stream_dst = compute_aspect_fit_rect(crop_w, crop_h, dst_width, dst_height);
            video_context.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&stream_dst));

            let pool_len = nv12_pool_size_for_fps(fps);
            let mut nv12_pool = Vec::with_capacity(pool_len);
            let mut nv12_out_views = Vec::with_capacity(pool_len);
            let mut nv12_readers = Vec::with_capacity(pool_len);
            let nv12_desc = D3D11_TEXTURE2D_DESC {
                Width: dst_width,
                Height: dst_height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };

            for _ in 0..pool_len {
                let mut tex = None;
                device
                    .CreateTexture2D(&nv12_desc, None, Some(&mut tex))
                    .map_err(|e| format!("CreateTexture2D(NV12): {}", e))?;
                let tex = tex.ok_or("CreateTexture2D(NV12) null")?;
                let ov = create_nv12_output_view(&video_device, &vp_enum, &tex)?;
                nv12_pool.push(tex);
                nv12_out_views.push(ov);
                nv12_readers.push(Arc::new(AtomicU32::new(0)));
            }

            let mut cap = Self {
                device,
                context,
                dxgi_manager,
                adapter_vendor,
                src_width,
                src_height,
                dst_width,
                dst_height,
                fps,
                hdr_tonemap,
                vp_max_in_w: src_width,
                vp_max_in_h: src_height,
                crop_rect,
                output1,
                duplication: None,
                last_dup_retry: Instant::now() - Duration::from_secs(1),
                video_device,
                video_context,
                vp_enum,
                vp,
                desktop_copy: None,
                desktop_copy_fmt: DXGI_FORMAT(0),
                desktop_input_view: None,
                nv12_pool,
                nv12_out_views,
                nv12_readers,
                pool_cursor: 0,
                last_valid_idx: 0,
                has_valid_frame: false,
            };

            cap.ensure_duplication()?;
            Ok(cap)
        }
    }

    fn ensure_duplication(&mut self) -> Result<(), String> {
        if self.duplication.is_some() {
            return Ok(());
        }
        unsafe {
            // When HDR tone mapping is enabled and this output is actively driving HDR, use
            // IDXGIOutput5::DuplicateOutput1 to receive unclipped scRGB fp16 / 10-bit PQ surfaces
            // so ID3D11VideoContext1 can perform genuine hardware HDR -> SDR tone mapping.
            // On SDR outputs, stick to 8-bit DuplicateOutput for minimum VRAM bandwidth.
            let output_is_hdr = self.hdr_tonemap
                && self
                    .output1
                    .cast::<IDXGIOutput6>()
                    .ok()
                    .and_then(|o6| o6.GetDesc1().ok())
                    .map(|d1| {
                        d1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                            || d1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
                    })
                    .unwrap_or(false);

            if output_is_hdr {
                if let Ok(out5) = self.output1.cast::<IDXGIOutput5>() {
                    let hdr_fmts = [
                        DXGI_FORMAT_R16G16B16A16_FLOAT,
                        DXGI_FORMAT_R10G10B10A2_UNORM,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                    ];
                    if let Ok(dup) = out5.DuplicateOutput1(&self.device, 0, &hdr_fmts) {
                        diag::log_info(
                            "capture",
                            "Enabled HDR DuplicateOutput1 (fp16/10-bit -> SDR VideoProcessor tone map)",
                        );
                        self.duplication = Some(dup);
                        return Ok(());
                    }
                }
            }

            let dup = self
                .output1
                .DuplicateOutput(&self.device)
                .map_err(|e| format!("DuplicateOutput: {}", e))?;
            self.duplication = Some(dup);
        }
        Ok(())
    }

    unsafe fn rebuild_video_processor(&mut self, in_w: u32, in_h: u32) -> Result<(), String> {
        let new_max_w = self.vp_max_in_w.max(in_w);
        let new_max_h = self.vp_max_in_h.max(in_h);
        let (vp_enum, vp) = create_video_processor(
            &self.video_device,
            &self.video_context,
            new_max_w,
            new_max_h,
            self.dst_width,
            self.dst_height,
            self.fps,
        )?;
        let mut new_views = Vec::with_capacity(self.nv12_pool.len());
        for tex in &self.nv12_pool {
            new_views.push(create_nv12_output_view(&self.video_device, &vp_enum, tex)?);
        }
        self.vp_enum = vp_enum;
        self.vp = vp;
        self.nv12_out_views = new_views;
        self.desktop_input_view = None;
        self.desktop_copy = None;
        self.vp_max_in_w = new_max_w;
        self.vp_max_in_h = new_max_h;
        diag::log_info(
            "capture",
            &format!("Rebuilt D3D11 VideoProcessor for expanded input {}x{}", new_max_w, new_max_h),
        );
        Ok(())
    }

    fn select_free_pool_slot(&mut self) -> Option<usize> {
        let n = self.nv12_pool.len();
        for offset in 0..n {
            let idx = (self.pool_cursor + offset) % n;
            if self.nv12_readers[idx].load(Ordering::Acquire) == 0 {
                self.pool_cursor = (idx + 1) % n;
                return Some(idx);
            }
        }
        None
    }

    /// Acquire a desktop frame (or reuse last GPU NV12 texture if screen is static or cursor-only update).
    pub fn capture_nv12(
        &mut self,
        timeout_ms: u32,
        skip_minor_copy: bool,
    ) -> Result<Option<TrackedNv12Frame>, CaptureError> {
        if self.duplication.is_none() {
            if self.last_dup_retry.elapsed() < Duration::from_millis(250) {
                return Ok(self.last_nv12_texture(FrameFreshness::Static));
            }
            self.last_dup_retry = Instant::now();
            if let Err(e) = self.ensure_duplication() {
                if unsafe { self.device.GetDeviceRemovedReason().is_err() } {
                    return Err(CaptureError::DeviceLost(format!(
                        "D3D11 device lost during DuplicateOutput: {}",
                        e
                    )));
                }
                return Ok(self.last_nv12_texture(FrameFreshness::Static));
            }
        }

        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut desktop_res: Option<IDXGIResource> = None;

            // Borrow `duplication` directly without COM clone (AddRef/Release) on every 60Hz tick
            let acquire_res = self
                .duplication
                .as_ref()
                .unwrap()
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut desktop_res);

            match acquire_res {
                Ok(()) => {
                    let dup_ref = self.duplication.as_ref().unwrap();
                    let frame_guard = DxgiFrameGuard { dup: dup_ref };

                    // Skip GPU CopyResource + VideoProcessorBlt on cursor-only metadata updates
                    if frame_info.LastPresentTime == 0
                        && frame_info.AccumulatedFrames == 0
                        && self.has_valid_frame
                    {
                        drop(frame_guard);
                        return Ok(self.last_nv12_texture(FrameFreshness::Static));
                    }

                    // Classify DXGI dirty/move rects (zero-allocation stack check) to avoid
                    // encoding 60 full 1440p frames/sec for a tiny blinking cursor or UI spinner.
                    let freshness = if self.has_valid_frame && self.src_width > 0 && self.src_height > 0 {
                        classify_dxgi_dirty_update(
                            dup_ref,
                            &frame_info,
                            self.src_width,
                            self.src_height,
                            self.crop_rect,
                        )
                    } else {
                        FrameFreshness::Full
                    };

                    if self.has_valid_frame
                        && (freshness == FrameFreshness::Static
                            || (freshness == FrameFreshness::Minor && skip_minor_copy))
                    {
                        drop(frame_guard);
                        return Ok(self.last_nv12_texture(freshness));
                    }

                    let acquired_tex: ID3D11Texture2D = desktop_res
                        .ok_or_else(|| CaptureError::Transient("AcquireNextFrame null resource".into()))?
                        .cast()
                        .map_err(|e| CaptureError::Transient(format!("Cast desktop tex: {}", e)))?;

                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    acquired_tex.GetDesc(&mut desc);

                    let need_vp_rebuild = desc.Width > self.vp_max_in_w || desc.Height > self.vp_max_in_h;
                    let need_recreate = need_vp_rebuild
                        || self.desktop_copy.is_none()
                        || self.desktop_copy_fmt != desc.Format
                        || desc.Width != self.src_width
                        || desc.Height != self.src_height;

                    if need_recreate {
                        // Drop `frame_guard` borrows before mutating `self`
                        let copy_desc = D3D11_TEXTURE2D_DESC {
                            Width: desc.Width,
                            Height: desc.Height,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: desc.Format,
                            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                            Usage: D3D11_USAGE_DEFAULT,
                            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0)
                                as u32,
                            CPUAccessFlags: 0,
                            MiscFlags: 0,
                        };
                        let mut copy_tex = None;
                        self.device
                            .CreateTexture2D(&copy_desc, None, Some(&mut copy_tex))
                            .map_err(|e| CaptureError::Transient(format!("CreateTexture2D(copy): {}", e)))?;
                        let copy_tex = copy_tex
                            .ok_or_else(|| CaptureError::Transient("copy_tex null".into()))?;

                        // GPU->GPU copy while desktop frame is acquired, then immediately release frame
                        self.context.CopyResource(&copy_tex, &acquired_tex);
                        drop(frame_guard);

                        if need_vp_rebuild {
                            self.rebuild_video_processor(desc.Width, desc.Height)
                                .map_err(CaptureError::Transient)?;
                        }

                        let res: ID3D11Resource = copy_tex
                            .cast()
                            .map_err(|e| CaptureError::Transient(format!("Cast copy res: {}", e)))?;
                        let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                            FourCC: 0,
                            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                                Texture2D: D3D11_TEX2D_VPIV {
                                    MipSlice: 0,
                                    ArraySlice: 0,
                                },
                            },
                        };
                        let mut iv = None;
                        self.video_device
                            .CreateVideoProcessorInputView(&res, &self.vp_enum, &iv_desc, Some(&mut iv))
                            .map_err(|e| {
                                CaptureError::Transient(format!("CreateVideoProcessorInputView: {}", e))
                            })?;

                        let src_rect = clamp_crop_rect(self.crop_rect, desc.Width, desc.Height);
                        let crop_w = (src_rect.right - src_rect.left).unsigned_abs();
                        let crop_h = (src_rect.bottom - src_rect.top).unsigned_abs();
                        let stream_dst =
                            compute_aspect_fit_rect(crop_w, crop_h, self.dst_width, self.dst_height);
                        self.video_context
                            .VideoProcessorSetStreamSourceRect(&self.vp, 0, true, Some(&src_rect));
                        self.video_context
                            .VideoProcessorSetStreamDestRect(&self.vp, 0, true, Some(&stream_dst));
                        apply_vp_input_colorspace(
                            &self.video_context,
                            &self.vp,
                            desc.Format,
                            self.hdr_tonemap,
                        );

                        self.desktop_copy = Some(copy_tex);
                        self.desktop_copy_fmt = desc.Format;
                        self.src_width = desc.Width;
                        self.src_height = desc.Height;
                        self.desktop_input_view = iv;
                    } else {
                        let copy_tex = self.desktop_copy.as_ref().unwrap();
                        self.context.CopyResource(copy_tex, &acquired_tex);
                        drop(frame_guard);
                    }

                    // Pick an NV12 pool texture that is NOT currently being read by the async HW MFT
                    let Some(idx) = self.select_free_pool_slot() else {
                        return Ok(self.last_nv12_texture(FrameFreshness::Static));
                    };

                    let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                        Enable: true.into(),
                        OutputIndex: 0,
                        InputFrameOrField: 0,
                        PastFrames: 0,
                        FutureFrames: 0,
                        ppPastSurfaces: std::ptr::null_mut(),
                        pInputSurface: std::mem::ManuallyDrop::new(self.desktop_input_view.clone()),
                        ppFutureSurfaces: std::ptr::null_mut(),
                        ppPastSurfacesRight: std::ptr::null_mut(),
                        pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                        ppFutureSurfacesRight: std::ptr::null_mut(),
                    };

                    let blt_res = self.video_context.VideoProcessorBlt(
                        &self.vp,
                        &self.nv12_out_views[idx],
                        0,
                        std::slice::from_ref(&stream),
                    );

                    std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
                    std::mem::ManuallyDrop::drop(&mut stream.pInputSurfaceRight);

                    if let Err(e) = blt_res {
                        if self.device.GetDeviceRemovedReason().is_err() {
                            return Err(CaptureError::DeviceLost(format!(
                                "GPU Device Lost during VideoProcessorBlt: {}",
                                e
                            )));
                        }
                        return Err(CaptureError::Transient(format!("VideoProcessorBlt: {}", e)));
                    }

                    self.context.Flush();
                    self.last_valid_idx = idx;
                    self.has_valid_frame = true;

                    Ok(Some(TrackedNv12Frame {
                        texture: self.nv12_pool[idx].clone(),
                        lease: SlotLease::acquire(&self.nv12_readers[idx]),
                        freshness,
                    }))
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    Ok(self.last_nv12_texture(FrameFreshness::Static))
                }
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST || e.code() == E_ACCESSDENIED => {
                    self.duplication = None;
                    self.last_dup_retry = Instant::now();
                    let _ = self.ensure_duplication();
                    Ok(self.last_nv12_texture(FrameFreshness::Static))
                }
                Err(e)
                    if e.code() == DXGI_ERROR_DEVICE_REMOVED
                        || e.code() == DXGI_ERROR_DEVICE_RESET =>
                {
                    self.duplication = None;
                    Err(CaptureError::DeviceLost(format!(
                        "DXGI device removed/reset: {}",
                        e
                    )))
                }
                Err(e) => {
                    if self.device.GetDeviceRemovedReason().is_err() {
                        Err(CaptureError::DeviceLost(format!("DXGI device lost: {}", e)))
                    } else {
                        Err(CaptureError::Transient(format!("AcquireNextFrame error: {}", e)))
                    }
                }
            }
        }
    }

    fn last_nv12_texture(&self, freshness: FrameFreshness) -> Option<TrackedNv12Frame> {
        if !self.has_valid_frame {
            return None;
        }
        let idx = self.last_valid_idx;
        Some(TrackedNv12Frame {
            texture: self.nv12_pool[idx].clone(),
            lease: SlotLease::acquire(&self.nv12_readers[idx]),
            freshness,
        })
    }
}

fn rect_intersect_area(a: RECT, b: RECT) -> u64 {
    let l = a.left.max(b.left);
    let t = a.top.max(b.top);
    let r = a.right.min(b.right);
    let bt = a.bottom.min(b.bottom);
    if r > l && bt > t {
        ((r - l) as u64) * ((bt - t) as u64)
    } else {
        0
    }
}

/// Zero-allocation classification of DXGI frame dirty/move metadata.
/// - Fullscreen / DirectFlip / MPO presents (`TotalMetadataBufferSize == 0`) always return `Full`.
/// - Active games, video playback, scrolling, or window motion (>= 2% area) return `Full`.
/// - Tiny localized UI repaints (< 2% area, e.g. blinking caret, clock, spinner) return `Minor`.
/// - Updates completely outside `crop_rect` (Region mode) return `Static`.
unsafe fn classify_dxgi_dirty_update(
    dup: &IDXGIOutputDuplication,
    frame_info: &DXGI_OUTDUPL_FRAME_INFO,
    screen_w: u32,
    screen_h: u32,
    crop_rect: Option<RECT>,
) -> FrameFreshness {
    if frame_info.TotalMetadataBufferSize == 0 || screen_w == 0 || screen_h == 0 {
        return FrameFreshness::Full;
    }

    let bounds = clamp_crop_rect(crop_rect, screen_w, screen_h);
    let total_pixels = ((bounds.right - bounds.left).max(1) as u64)
        * ((bounds.bottom - bounds.top).max(1) as u64);
    let minor_threshold = (total_pixels / 50).max(256); // 2.0% of captured area

    let mut moved = [DXGI_OUTDUPL_MOVE_RECT::default(); 16];
    let mut move_req: u32 = 0;
    if dup
        .GetFrameMoveRects(
            std::mem::size_of_val(&moved) as u32,
            moved.as_mut_ptr(),
            &mut move_req,
        )
        .is_err()
    {
        return FrameFreshness::Full;
    }
    let move_count = (move_req as usize) / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
    let mut changed_pixels: u64 = 0;
    for mr in &moved[..move_count] {
        changed_pixels = changed_pixels.saturating_add(rect_intersect_area(mr.DestinationRect, bounds));
        if changed_pixels >= minor_threshold {
            return FrameFreshness::Full;
        }
    }

    let mut dirty = [RECT::default(); 32];
    let mut dirty_req: u32 = 0;
    if dup
        .GetFrameDirtyRects(
            std::mem::size_of_val(&dirty) as u32,
            dirty.as_mut_ptr(),
            &mut dirty_req,
        )
        .is_err()
    {
        return FrameFreshness::Full;
    }
    let dirty_count = (dirty_req as usize) / std::mem::size_of::<RECT>();
    for r in &dirty[..dirty_count] {
        changed_pixels = changed_pixels.saturating_add(rect_intersect_area(*r, bounds));
        if changed_pixels >= minor_threshold {
            return FrameFreshness::Full;
        }
    }

    if changed_pixels == 0 {
        FrameFreshness::Static
    } else {
        FrameFreshness::Minor
    }
}

pub unsafe fn create_video_processor(
    video_device: &ID3D11VideoDevice,
    video_context: &ID3D11VideoContext,
    in_w: u32,
    in_h: u32,
    dst_w: u32,
    dst_h: u32,
    fps: u32,
) -> Result<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor), String> {
    let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        },
        InputWidth: in_w.max(64),
        InputHeight: in_h.max(64),
        OutputFrameRate: DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        },
        OutputWidth: dst_w,
        OutputHeight: dst_h,
        Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
    };

    let vp_enum = video_device
        .CreateVideoProcessorEnumerator(&content_desc)
        .map_err(|e| format!("CreateVideoProcessorEnumerator: {}", e))?;
    let vp = video_device
        .CreateVideoProcessor(&vp_enum, 0)
        .map_err(|e| format!("CreateVideoProcessor: {}", e))?;

    let mut in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
    in_cs._bitfield = 0; // RGB full range (0..255)
    video_context.VideoProcessorSetStreamColorSpace(&vp, 0, &in_cs);

    let mut out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
    // Bit 2: YCbCr_Matrix = 1 (BT.709), Bit 4: Nominal_Range = 1 (16-235)
    out_cs._bitfield = (1 << 2) | (1 << 4);
    video_context.VideoProcessorSetOutputColorSpace(&vp, &out_cs);

    let bg = studio_black_ycbcr();
    video_context.VideoProcessorSetOutputBackgroundColor(&vp, true, &bg);

    let target_rect = RECT {
        left: 0,
        top: 0,
        right: dst_w as i32,
        bottom: dst_h as i32,
    };
    video_context.VideoProcessorSetOutputTargetRect(&vp, true, Some(&target_rect));

    Ok((vp_enum, vp))
}

pub unsafe fn create_nv12_output_view(
    video_device: &ID3D11VideoDevice,
    vp_enum: &ID3D11VideoProcessorEnumerator,
    tex: &ID3D11Texture2D,
) -> Result<ID3D11VideoProcessorOutputView, String> {
    let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
        },
    };
    let res: ID3D11Resource = tex.cast().map_err(|e| format!("Cast res: {}", e))?;
    let mut ov = None;
    video_device
        .CreateVideoProcessorOutputView(&res, vp_enum, &out_view_desc, Some(&mut ov))
        .map_err(|e| format!("CreateVideoProcessorOutputView: {}", e))?;
    ov.ok_or_else(|| "OutputView null".to_string())
}
