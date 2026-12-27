use crate::app_detect;
use crate::capture::{
    apply_vp_input_colorspace, clamp_crop_rect, compute_aspect_fit_rect, create_nv12_output_view,
    create_video_processor, format_device_removed_reason, nv12_pool_size_for_fps, CaptureError,
    CapturePoll, SlotLease, TrackedNv12Frame,
};
use crate::compat::{self, GpuVendor};
use crate::devices::resolve_target_window;
use crate::diag;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
    GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VPIV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGIDevice3, IDXGIFactory1,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Media::MediaFoundation::{IMFDXGIDeviceManager, MFCreateDXGIDeviceManager};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindow};

/// RAII guard so a WinRT `Direct3D11CaptureFrame` is ALWAYS closed on every return/error path.
struct WgcFrameGuard(Option<Direct3D11CaptureFrame>);

impl WgcFrameGuard {
    fn new(frame: Direct3D11CaptureFrame) -> Self {
        Self(Some(frame))
    }

    fn get(&self) -> &Direct3D11CaptureFrame {
        self.0.as_ref().unwrap()
    }
}

impl Drop for WgcFrameGuard {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            let _ = f.Close();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WgcTargetKind {
    Window,
    Monitor,
}

pub struct WgcCapture {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub dxgi_manager: IMFDXGIDeviceManager,
    pub adapter_vendor: GpuVendor,
    pub dst_width: u32,
    pub dst_height: u32,
    fps: u32,
    hdr_tonemap: bool,
    capture_cursor: bool,
    kind: WgcTargetKind,
    crop_rect: Option<RECT>,
    vp_max_in_w: u32,
    vp_max_in_h: u32,

    d3d_winrt_device: IDirect3DDevice,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    vp_enum: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,

    // Target window tracking & auto-reattach metadata
    target_hwnd: Option<HWND>,
    target_exe: String,
    target_title: String,
    resolved_app_name: String,
    last_reattach_try: Instant,
    attach_fail_streak: u32,
    started_without_window: bool,
    was_iconic: bool,
    needs_restore_check: bool,
    last_wgc_frame_at: Instant,

    // Active WinRT capture objects
    _item: Option<GraphicsCaptureItem>,
    frame_pool: Option<Direct3D11CaptureFramePool>,
    session: Option<GraphicsCaptureSession>,
    pool_size: SizeInt32,
    pool_pixel_format: DirectXPixelFormat,
    prefer_hdr_pool: bool,

    // Cached input copy texture & VP input view (resized dynamically when window resizes)
    src_copy: Option<ID3D11Texture2D>,
    src_copy_fmt: DXGI_FORMAT,
    src_copy_w: u32,
    src_copy_h: u32,
    last_content_w: u32,
    last_content_h: u32,
    src_input_view: Option<ID3D11VideoProcessorInputView>,

    // Adaptive GPU NV12 pool with active reader tracking
    nv12_pool: Vec<ID3D11Texture2D>,
    nv12_out_views: Vec<ID3D11VideoProcessorOutputView>,
    nv12_readers: Vec<Arc<AtomicU32>>,
    pool_cursor: usize,
    last_valid_idx: usize,
    has_valid_frame: bool,
}

impl WgcCapture {
    #[allow(clippy::too_many_arguments)]
    pub fn new_window(
        adapter_index: u32,
        initial_hwnd: Option<HWND>,
        target_exe: String,
        target_title: String,
        dst_width: u32,
        dst_height: u32,
        fps: u32,
        hdr_tonemap: bool,
        capture_cursor: bool,
        gpu_priority_boost: bool,
    ) -> Result<Self, String> {
        let mut cap = Self::create_base(
            adapter_index,
            WgcTargetKind::Window,
            None,
            dst_width,
            dst_height,
            fps,
            hdr_tonemap,
            capture_cursor,
            gpu_priority_boost,
            initial_hwnd,
            target_exe,
            target_title,
        )?;
        if let Some(hwnd) = initial_hwnd {
            // Exclusive fullscreen games (e.g. PUBG) are minimized (`IsIconic == true`) when
            // selected from ReplayRS Settings. Defer WGC attach until the user switches back into
            // the game so engine startup never fails on a minimized fullscreen HWND.
            let is_min = unsafe { IsIconic(hwnd).as_bool() };
            if is_min {
                cap.target_hwnd = Some(hwnd);
                cap.was_iconic = true;
                cap.started_without_window = true;
                diag::log_info(
                    "wgc_capture",
                    "Target window is minimized; deferring WGC attach until restored",
                );
            } else if let Err(e) = cap.attach_hwnd(hwnd) {
                cap.target_hwnd = Some(hwnd);
                cap.started_without_window = true;
                cap.last_reattach_try = Instant::now();
                if unsafe { IsIconic(hwnd).as_bool() } {
                    cap.was_iconic = true;
                    diag::log_warn(
                        "wgc_capture",
                        &format!("Target window minimized during attach ({}); deferring", e),
                    );
                } else {
                    cap.attach_fail_streak = 1;
                    log_deferred_attach_failure("Initial WGC attach", &e, cap.attach_fail_streak);
                }
            }
        }
        Ok(cap)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_monitor(
        adapter_index: u32,
        hmonitor: HMONITOR,
        crop_rect: Option<RECT>,
        dst_width: u32,
        dst_height: u32,
        fps: u32,
        hdr_tonemap: bool,
        capture_cursor: bool,
        gpu_priority_boost: bool,
    ) -> Result<Self, String> {
        let mut cap = Self::create_base(
            adapter_index,
            WgcTargetKind::Monitor,
            crop_rect,
            dst_width,
            dst_height,
            fps,
            hdr_tonemap,
            capture_cursor,
            gpu_priority_boost,
            None,
            String::new(),
            String::new(),
        )?;
        cap.attach_monitor(hmonitor)?;
        Ok(cap)
    }

    #[allow(clippy::too_many_arguments)]
    fn create_base(
        adapter_index: u32,
        kind: WgcTargetKind,
        crop_rect: Option<RECT>,
        dst_width: u32,
        dst_height: u32,
        fps: u32,
        hdr_tonemap: bool,
        capture_cursor: bool,
        gpu_priority_boost: bool,
        initial_hwnd: Option<HWND>,
        target_exe: String,
        target_title: String,
    ) -> Result<Self, String> {
        if !compat::is_wgc_supported() {
            return Err("Windows Graphics Capture (WGC) is not supported on this Windows version (requires Windows 10 1903+)".to_string());
        }

        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1: {}", e))?;
            let (adapter1, resolved_idx) = match factory.EnumAdapters1(adapter_index) {
                Ok(a) => (a, adapter_index),
                Err(_) => (
                    factory
                        .EnumAdapters1(0)
                        .map_err(|e| format!("EnumAdapters1(0): {}", e))?,
                    0,
                ),
            };
            let adapter_vendor = compat::detect_adapter_vendor(resolved_idx);
            let prefer_hdr_pool = hdr_tonemap && compat::is_adapter_any_output_hdr(resolved_idx);
            let adapter: IDXGIAdapter = adapter1
                .cast()
                .map_err(|e| format!("Cast IDXGIAdapter: {}", e))?;

            let feature_levels = [
                D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_10_0,
            ];
            let mut device = None;
            let mut context = None;
            if D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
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
                .map_err(|e| format!("D3D11CreateDevice(WGC): {}", e))?;
            }

            let device = device.ok_or("D3D11CreateDevice returned null device")?;
            let context = context.ok_or("D3D11CreateDevice returned null context")?;

            let mt: ID3D11Multithread = device
                .cast()
                .map_err(|e| format!("Cast ID3D11Multithread: {}", e))?;
            let _ = mt.SetMultithreadProtected(true);
            if gpu_priority_boost {
                let _ = crate::rt_prio::try_boost_gpu_thread_priority(&device);
            }

            let dxgi_device: IDXGIDevice = device
                .cast()
                .map_err(|e| format!("Cast IDXGIDevice: {}", e))?;
            let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
                .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice: {}", e))?;
            let d3d_winrt_device: IDirect3DDevice = inspectable
                .cast()
                .map_err(|e| format!("Cast IDirect3DDevice: {}", e))?;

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

            let init_vp_w = dst_width.max(2560);
            let init_vp_h = dst_height.max(1440);
            let (vp_enum, vp) = create_video_processor(
                &video_device,
                &video_context,
                init_vp_w,
                init_vp_h,
                dst_width,
                dst_height,
                fps,
            )?;

            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: dst_width as i32,
                bottom: dst_height as i32,
            };
            video_context.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst_rect));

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

            let resolved_app_name = if kind == WgcTargetKind::Window {
                initial_hwnd
                    .map(app_detect::detect_app_name_for_hwnd)
                    .filter(|s| !s.is_empty() && s != "Desktop")
                    .unwrap_or_else(|| {
                        if !target_title.is_empty() {
                            app_detect::sanitize_folder_name(&target_title)
                        } else if !target_exe.is_empty() {
                            app_detect::sanitize_folder_name(&target_exe)
                        } else {
                            "Window".to_string()
                        }
                    })
            } else {
                String::new()
            };

            Ok(Self {
                device,
                context,
                dxgi_manager,
                adapter_vendor,
                dst_width,
                dst_height,
                fps,
                hdr_tonemap,
                capture_cursor,
                kind,
                crop_rect,
                vp_max_in_w: init_vp_w,
                vp_max_in_h: init_vp_h,
                d3d_winrt_device,
                video_device,
                video_context,
                vp_enum,
                vp,
                target_hwnd: None,
                target_exe,
                target_title,
                resolved_app_name,
                last_reattach_try: Instant::now() - Duration::from_secs(2),
                attach_fail_streak: 0,
                started_without_window: kind == WgcTargetKind::Window && initial_hwnd.is_none(),
                was_iconic: false,
                needs_restore_check: false,
                last_wgc_frame_at: Instant::now(),
                _item: None,
                frame_pool: None,
                session: None,
                pool_size: SizeInt32 { Width: 0, Height: 0 },
                pool_pixel_format: DirectXPixelFormat::B8G8R8A8UIntNormalized,
                prefer_hdr_pool,
                src_copy: None,
                src_copy_fmt: DXGI_FORMAT(0),
                src_copy_w: 0,
                src_copy_h: 0,
                last_content_w: 0,
                last_content_h: 0,
                src_input_view: None,
                nv12_pool,
                nv12_out_views,
                nv12_readers,
                pool_cursor: 0,
                last_valid_idx: 0,
                has_valid_frame: false,
            })
        }
    }

    pub fn backend_label(&self) -> &'static str {
        match self.kind {
            WgcTargetKind::Window => "WGC Window",
            WgcTargetKind::Monitor => "WGC Monitor",
        }
    }

    pub fn native_size_if_changed(&self, current_w: u32, current_h: u32) -> Option<(u32, u32)> {
        if self.kind != WgcTargetKind::Window
            || !self.started_without_window
            || self.last_content_w < 64
            || self.last_content_h < 64
        {
            return None;
        }
        let even_w = (self.last_content_w / 2 * 2).max(64);
        let even_h = (self.last_content_h / 2 * 2).max(64);
        if even_w != current_w || even_h != current_h {
            Some((even_w, even_h))
        } else {
            None
        }
    }

    fn close_session(&mut self) {
        if let Some(s) = self.session.take() {
            let _ = s.Close();
        }
        if let Some(p) = self.frame_pool.take() {
            let _ = p.Close();
        }
        self._item = None;
        self.pool_size = SizeInt32 { Width: 0, Height: 0 };
    }

    fn detach(&mut self) {
        self.close_session();
        self.target_hwnd = None;
        self.attach_fail_streak = 0;
    }

    fn start_item_session(&mut self, item: GraphicsCaptureItem) -> Result<(), String> {
        let mut item_size = item
            .Size()
            .map_err(|e| format!("GraphicsCaptureItem::Size: {}", e))?;
        if item_size.Width < 2 || item_size.Height < 2 {
            item_size = SizeInt32 {
                Width: self.dst_width as i32,
                Height: self.dst_height as i32,
            };
        }

        // Prefer unclipped scRGB fp16 only when HDR tone mapping is enabled on an HDR-active adapter;
        // otherwise stay on 8-bit BGRA8 for minimum VRAM bandwidth.
        let (frame_pool, chosen_fmt) = if self.prefer_hdr_pool {
            match Direct3D11CaptureFramePool::CreateFreeThreaded(
                &self.d3d_winrt_device,
                DirectXPixelFormat::R16G16B16A16Float,
                2,
                item_size,
            ) {
                Ok(fp) => {
                    diag::log_info(
                        "wgc_capture",
                        "Enabled WGC HDR fp16 capture pool -> SDR VideoProcessor tone map",
                    );
                    (fp, DirectXPixelFormat::R16G16B16A16Float)
                }
                Err(_) => (
                    Direct3D11CaptureFramePool::CreateFreeThreaded(
                        &self.d3d_winrt_device,
                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                        2,
                        item_size,
                    )
                    .map_err(|e| format!("CreateFreeThreaded: {}", e))?,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                ),
            }
        } else {
            (
                Direct3D11CaptureFramePool::CreateFreeThreaded(
                    &self.d3d_winrt_device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    2,
                    item_size,
                )
                .map_err(|e| format!("CreateFreeThreaded: {}", e))?,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
            )
        };

        let session = frame_pool
            .CreateCaptureSession(&item)
            .map_err(|e| format!("CreateCaptureSession: {}", e))?;

        // Gracefully ignored on Windows 10 builds < 2104 / 2004
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(self.capture_cursor);

        session
            .StartCapture()
            .map_err(|e| format!("StartCapture: {}", e))?;

        self.pool_size = item_size;
        self.pool_pixel_format = chosen_fmt;
        self._item = Some(item);
        self.frame_pool = Some(frame_pool);
        self.session = Some(session);
        Ok(())
    }

    fn attach_hwnd(&mut self, hwnd: HWND) -> Result<(), String> {
        // Close any active session/pool without wiping `self.target_hwnd` so a transient
        // `CreateForWindow` error during fullscreen mode switch doesn't lose track of the window.
        self.close_session();
        unsafe {
            let interop: IGraphicsCaptureItemInterop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                    .map_err(|e| format!("GraphicsCaptureItem factory: {}", e))?;
            let item: GraphicsCaptureItem = interop
                .CreateForWindow(hwnd)
                .map_err(|e| format!("CreateForWindow: {}", e))?;

            self.start_item_session(item)?;
            let app_name = app_detect::detect_app_name_for_hwnd(hwnd);
            if !app_name.is_empty() && app_name != "Desktop" {
                self.resolved_app_name = app_name;
            }
            self.target_hwnd = Some(hwnd);
        }
        Ok(())
    }

    fn attach_monitor(&mut self, hmonitor: HMONITOR) -> Result<(), String> {
        self.detach();
        unsafe {
            let interop: IGraphicsCaptureItemInterop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                    .map_err(|e| format!("GraphicsCaptureItem factory: {}", e))?;
            let item: GraphicsCaptureItem = interop
                .CreateForMonitor(hmonitor)
                .map_err(|e| format!("CreateForMonitor: {}", e))?;
            self.start_item_session(item)?;
        }
        Ok(())
    }

    pub fn active_app_name(&self) -> Option<String> {
        if self.kind != WgcTargetKind::Window {
            return None;
        }
        if let Some(hwnd) = self.target_hwnd {
            if unsafe { IsWindow(hwnd).as_bool() } {
                let live = app_detect::detect_app_name_for_hwnd(hwnd);
                if !live.is_empty() && live != "Desktop" {
                    return Some(live);
                }
            }
        }
        Some(self.resolved_app_name.clone())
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
        self.src_input_view = None;
        self.src_copy = None;
        self.last_content_w = 0;
        self.vp_max_in_w = new_max_w;
        self.vp_max_in_h = new_max_h;
        diag::log_info(
            "wgc_capture",
            &format!("Rebuilt WGC VideoProcessor for {}x{}", new_max_w, new_max_h),
        );
        Ok(())
    }

    fn find_free_pool_slot(&self) -> Option<usize> {
        let n = self.nv12_pool.len();
        for offset in 0..n {
            let idx = (self.pool_cursor + offset) % n;
            if self.nv12_readers[idx].load(Ordering::Acquire) == 0 {
                return Some(idx);
            }
        }
        None
    }

    pub fn capture_nv12(&mut self) -> Result<CapturePoll, CaptureError> {
        if self.kind == WgcTargetKind::Window {
            let alive = self
                .target_hwnd
                .map(|h| unsafe { IsWindow(h).as_bool() })
                .unwrap_or(false);

            if !alive {
                if self.session.is_some() {
                    self.detach();
                }
                if self.last_reattach_try.elapsed() >= Duration::from_millis(500) {
                    self.last_reattach_try = Instant::now();
                    if let Some(win) = resolve_target_window(0, &self.target_exe, &self.target_title) {
                        let found_hwnd = HWND(win.hwnd as *mut _);
                        if win.is_minimized {
                            // Remember minimized fullscreen window and defer WGC attach until restored.
                            self.target_hwnd = Some(found_hwnd);
                            self.was_iconic = true;
                            self.attach_fail_streak = 0;
                            self.started_without_window = true;
                            if !win.app_name.is_empty() && win.app_name != "Desktop" {
                                self.resolved_app_name = win.app_name;
                            }
                        } else {
                            match self.attach_hwnd(found_hwnd) {
                                Ok(()) => {
                                    self.attach_fail_streak = 0;
                                }
                                Err(e) => {
                                    self.target_hwnd = Some(found_hwnd);
                                    self.started_without_window = true;
                                    self.attach_fail_streak = 1;
                                    if !win.app_name.is_empty() && win.app_name != "Desktop" {
                                        self.resolved_app_name = win.app_name;
                                    }
                                    log_deferred_attach_failure(
                                        "Discovered window WGC attach",
                                        &e,
                                        self.attach_fail_streak,
                                    );
                                }
                            }
                        }
                    }
                }
                return Ok(CapturePoll::Unchanged);
            }

            if let Some(hwnd) = self.target_hwnd {
                if unsafe { IsIconic(hwnd).as_bool() } {
                    self.was_iconic = true;
                    // Reset backoff while minimized so restore retries quickly (250ms)
                    self.attach_fail_streak = 0;
                    return Ok(CapturePoll::Unchanged);
                }
                // Window is live and not minimized: attach now if deferred while minimized,
                // or recover cleanly if WGC stalled after an exclusive-fullscreen Alt-Tab restore.
                if self.session.is_none() {
                    let retry_wait = reattach_backoff_for_streak(self.attach_fail_streak);
                    if self.last_reattach_try.elapsed() >= retry_wait {
                        self.last_reattach_try = Instant::now();
                        match self.attach_hwnd(hwnd) {
                            Ok(()) => {
                                self.attach_fail_streak = 0;
                                self.was_iconic = false;
                                self.needs_restore_check = true;
                                self.last_wgc_frame_at = Instant::now();
                                diag::log_info(
                                    "wgc_capture",
                                    "Attached WGC session after target window restored",
                                );
                            }
                            Err(e) => {
                                self.attach_fail_streak = self.attach_fail_streak.saturating_add(1);
                                log_deferred_attach_failure(
                                    "Deferred WGC attach retry",
                                    &e,
                                    self.attach_fail_streak,
                                );
                            }
                        }
                    }
                    return Ok(CapturePoll::Unchanged);
                } else if self.was_iconic {
                    self.was_iconic = false;
                    self.needs_restore_check = true;
                    // Give WGC 700ms to resume producing frames after fullscreen restore;
                    // if stalled, re-create the session once automatically below.
                    self.last_wgc_frame_at = Instant::now();
                }
            }
        }

        let Some(ref pool) = self.frame_pool else {
            return Ok(CapturePoll::Unchanged);
        };

        let mut latest_frame: Option<WgcFrameGuard> = None;
        while let Ok(frame) = pool.TryGetNextFrame() {
            latest_frame = Some(WgcFrameGuard::new(frame));
        }

        let Some(frame_guard) = latest_frame else {
            // If a fullscreen game restored from minimize and WGC stopped delivering frames,
            // auto-reattach once after 700ms so capture resumes cleanly (never churns static windows).
            if self.kind == WgcTargetKind::Window
                && self.needs_restore_check
                && self.last_wgc_frame_at.elapsed() >= Duration::from_millis(700)
            {
                self.needs_restore_check = false;
                if let Some(hwnd) = self.target_hwnd {
                    if unsafe { IsWindow(hwnd).as_bool() && !IsIconic(hwnd).as_bool() } {
                        self.last_reattach_try = Instant::now();
                        diag::log_info(
                            "wgc_capture",
                            "WGC stalled after fullscreen restore; recreating capture session",
                        );
                        let _ = self.attach_hwnd(hwnd);
                        self.last_wgc_frame_at = Instant::now();
                    }
                }
            }
            return Ok(CapturePoll::Unchanged);
        };
        self.needs_restore_check = false;
        self.last_wgc_frame_at = Instant::now();

        // Check NV12 pool slot availability BEFORE GPU CopyResource so backpressure never
        // wastes GPU bandwidth or hides a real dropped frame as CapturePoll::Unchanged.
        let Some(idx) = self.find_free_pool_slot() else {
            drop(frame_guard);
            return Ok(CapturePoll::PoolExhausted);
        };

        let content_size = frame_guard.get().ContentSize().unwrap_or(self.pool_size);
        let surface = match frame_guard.get().Surface() {
            Ok(s) => s,
            Err(_) => return Ok(CapturePoll::Unchanged),
        };

        let access: IDirect3DDxgiInterfaceAccess = match surface.cast() {
            Ok(a) => a,
            Err(_) => return Ok(CapturePoll::Unchanged),
        };

        let acquired_tex: ID3D11Texture2D = match unsafe { access.GetInterface() } {
            Ok(t) => t,
            Err(_) => return Ok(CapturePoll::Unchanged),
        };

        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            acquired_tex.GetDesc(&mut desc);

            if desc.Width > self.vp_max_in_w || desc.Height > self.vp_max_in_h {
                self.rebuild_video_processor(desc.Width, desc.Height)
                    .map_err(CaptureError::Transient)?;
            }

            let valid_w = (content_size.Width.max(2) as u32).min(desc.Width);
            let valid_h = (content_size.Height.max(2) as u32).min(desc.Height);

            let need_recreate = self.src_copy.is_none()
                || self.src_copy_fmt != desc.Format
                || self.src_copy_w != desc.Width
                || self.src_copy_h != desc.Height;

            if need_recreate {
                let copy_desc = D3D11_TEXTURE2D_DESC {
                    Width: desc.Width,
                    Height: desc.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: desc.Format,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut copy_tex = None;
                self.device
                    .CreateTexture2D(&copy_desc, None, Some(&mut copy_tex))
                    .map_err(|e| CaptureError::Transient(format!("CreateTexture2D(wgc copy): {}", e)))?;
                let copy_tex = copy_tex
                    .ok_or_else(|| CaptureError::Transient("wgc copy_tex null".into()))?;

                let res: ID3D11Resource = copy_tex
                    .cast()
                    .map_err(|e| CaptureError::Transient(format!("Cast wgc copy res: {}", e)))?;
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
                        CaptureError::Transient(format!("CreateVideoProcessorInputView(wgc): {}", e))
                    })?;

                apply_vp_input_colorspace(
                    &self.video_context,
                    &self.vp,
                    desc.Format,
                    self.hdr_tonemap,
                );

                self.src_copy = Some(copy_tex);
                self.src_copy_fmt = desc.Format;
                self.src_copy_w = desc.Width;
                self.src_copy_h = desc.Height;
                self.src_input_view = iv;
                self.last_content_w = 0;
            }

            if valid_w != self.last_content_w || valid_h != self.last_content_h {
                let src_rect = if self.kind == WgcTargetKind::Monitor && self.crop_rect.is_some() {
                    clamp_crop_rect(self.crop_rect, valid_w, valid_h)
                } else {
                    RECT {
                        left: 0,
                        top: 0,
                        right: valid_w as i32,
                        bottom: valid_h as i32,
                    }
                };
                let eff_w = (src_rect.right - src_rect.left).unsigned_abs();
                let eff_h = (src_rect.bottom - src_rect.top).unsigned_abs();
                let dst_rect =
                    compute_aspect_fit_rect(eff_w, eff_h, self.dst_width, self.dst_height);
                self.video_context
                    .VideoProcessorSetStreamSourceRect(&self.vp, 0, true, Some(&src_rect));
                self.video_context
                    .VideoProcessorSetStreamDestRect(&self.vp, 0, true, Some(&dst_rect));
                self.last_content_w = valid_w;
                self.last_content_h = valid_h;
            }

            let copy_tex = self.src_copy.as_ref().unwrap();
            self.context.CopyResource(copy_tex, &acquired_tex);
            drop(acquired_tex);
            drop(access);
            drop(surface);
            drop(frame_guard);

            if content_size.Width >= 2
                && content_size.Height >= 2
                && (content_size.Width != self.pool_size.Width
                    || content_size.Height != self.pool_size.Height)
            {
                if let Some(ref p) = self.frame_pool {
                    if p.Recreate(
                        &self.d3d_winrt_device,
                        self.pool_pixel_format,
                        2,
                        content_size,
                    )
                    .is_ok()
                    {
                        self.pool_size = content_size;
                    }
                }
            }

            self.pool_cursor = (idx + 1) % self.nv12_pool.len();

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: std::mem::ManuallyDrop::new(self.src_input_view.clone()),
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
                if let Some(tdr) = format_device_removed_reason(&self.device) {
                    diag::log_error("wgc_capture", &format!("WGC TDR during VideoProcessorBlt: {}", tdr));
                    return Err(CaptureError::DeviceLost(format!(
                        "WGC GPU Device Lost during VideoProcessorBlt ({}): {}",
                        tdr, e
                    )));
                }
                return Err(CaptureError::Transient(format!("VideoProcessorBlt(wgc): {}", e)));
            }

            self.context.Flush();
            self.last_valid_idx = idx;
            self.has_valid_frame = true;

            Ok(CapturePoll::Fresh(TrackedNv12Frame {
                texture: self.nv12_pool[idx].clone(),
                lease: SlotLease::acquire(&self.nv12_readers[idx]),
            }))
        }
    }

    pub fn last_nv12_texture(&self) -> Option<TrackedNv12Frame> {
        if !self.has_valid_frame {
            return None;
        }
        let idx = self.last_valid_idx;
        Some(TrackedNv12Frame {
            texture: self.nv12_pool[idx].clone(),
            lease: SlotLease::acquire(&self.nv12_readers[idx]),
        })
    }

    pub fn trim_gpu_memory(&self) {
        unsafe {
            if let Ok(dxgi3) = self.device.cast::<IDXGIDevice3>() {
                dxgi3.Trim();
            }
        }
    }
}

impl Drop for WgcCapture {
    fn drop(&mut self) {
        self.detach();
    }
}

fn is_access_denied_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("0x80070005")
        || lower.contains("e_accessdenied")
        || lower.contains("access is denied")
        || lower.contains("アクセスが拒否されました")
}

fn reattach_backoff_for_streak(fail_streak: u32) -> Duration {
    match fail_streak {
        0 => Duration::from_millis(250),
        1 => Duration::from_millis(500),
        2 => Duration::from_millis(1000),
        _ => Duration::from_millis(2000),
    }
}

fn log_deferred_attach_failure(context: &str, err: &str, fail_streak: u32) {
    // Always log the first failure immediately, then rate-limit periodic reminders (~every 30s at 2s backoff).
    if fail_streak != 1 && fail_streak % 15 != 0 {
        return;
    }
    if is_access_denied_error(err) {
        diag::log_warn(
            "wgc_capture",
            &format!(
                "{} failed with access denied ({}, attempt #{}). Target may be elevated as Administrator — run ReplayRS as Administrator if capture does not resume; retrying automatically in capture loop",
                context, err, fail_streak
            ),
        );
    } else {
        diag::log_warn(
            "wgc_capture",
            &format!(
                "{} failed ({}, attempt #{}); deferring and retrying automatically in capture loop",
                context, err, fail_streak
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::w;
    use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
    };

    #[test]
    fn access_denied_classifier_and_reattach_backoff_schedule() {
        assert!(is_access_denied_error("CreateForWindow: Access is denied. (0x80070005)"));
        assert!(is_access_denied_error("E_ACCESSDENIED"));
        assert!(is_access_denied_error("CreateForWindow: アクセスが拒否されました。"));
        assert!(!is_access_denied_error("CreateForWindow: The parameter is incorrect. (0x80070057)"));

        assert_eq!(reattach_backoff_for_streak(0), Duration::from_millis(250));
        assert_eq!(reattach_backoff_for_streak(1), Duration::from_millis(500));
        assert_eq!(reattach_backoff_for_streak(2), Duration::from_millis(1000));
        assert_eq!(reattach_backoff_for_streak(3), Duration::from_millis(2000));
        assert_eq!(reattach_backoff_for_streak(99), Duration::from_millis(2000));
    }

    #[test]
    fn new_window_defers_non_minimized_attach_failure_and_retries_cleanly() {
        if !compat::is_wgc_supported() {
            return;
        }
        unsafe {
            let ro_ok = RoInitialize(RO_INIT_MULTITHREADED).is_ok();
            // A message-only window (`HWND_MESSAGE`) is a valid non-minimized HWND (`IsWindow && !IsIconic`),
            // yet WinRT `IGraphicsCaptureItemInterop::CreateForWindow` rejects it (E_INVALIDARG),
            // exercising the exact non-minimized initial-attach deferral & retry backoff path live!
            let msg_hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("ReplayRS_WgcDeferTest"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                None,
                None,
                None,
            )
            .expect("CreateWindowExW HWND_MESSAGE");
            assert!(IsWindow(msg_hwnd).as_bool());
            assert!(!IsIconic(msg_hwnd).as_bool());

            let mut cap = match WgcCapture::new_window(
                0,
                Some(msg_hwnd),
                "TestGame".to_string(),
                "TestGame".to_string(),
                1280,
                720,
                60,
                false,
                true,
                false,
            ) {
                Ok(c) => c,
                Err(e)
                    if e.contains("ID3D11VideoDevice")
                        || e.contains("D3D11CreateDevice")
                        || e.contains("0x80004002") =>
                {
                    // Headless CI runners (e.g. Microsoft Basic Render Driver / WARP) lack
                    // a hardware ID3D11VideoDevice; skip gracefully rather than failing CI.
                    let _ = DestroyWindow(msg_hwnd);
                    if ro_ok {
                        RoUninitialize();
                    }
                    return;
                }
                Err(e) => {
                    let _ = DestroyWindow(msg_hwnd);
                    if ro_ok {
                        RoUninitialize();
                    }
                    panic!(
                        "new_window must defer non-minimized CreateForWindow error instead of failing: {}",
                        e
                    );
                }
            };

            assert_eq!(cap.target_hwnd, Some(msg_hwnd));
            assert!(cap.started_without_window);
            assert!(cap.session.is_none());
            assert_eq!(cap.attach_fail_streak, 1);

            // Immediate capture_nv12 returns Unchanged cleanly without aborting or busy-retrying
            let frame0 = cap.capture_nv12().expect("capture_nv12 must not error during deferral");
            assert!(matches!(frame0, CapturePoll::Unchanged));
            assert_eq!(cap.attach_fail_streak, 1, "must honor 500ms backoff before retry #2");

            // Force backoff expiry and confirm capture_nv12 attempts retry & increments backoff streak
            cap.last_reattach_try = Instant::now() - Duration::from_secs(1);
            let frame1 = cap.capture_nv12().expect("capture_nv12 retry must not error");
            assert!(matches!(frame1, CapturePoll::Unchanged));
            assert_eq!(cap.attach_fail_streak, 2);

            drop(cap);
            let _ = DestroyWindow(msg_hwnd);
            if ro_ok {
                RoUninitialize();
            }
        }
    }
}
