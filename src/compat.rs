use crate::config::{self, VideoCodec};
use crate::i18n::ResolvedLang;
use std::path::Path;
use windows::core::{Interface, PCWSTR};
use windows::Graphics::Capture::GraphicsCaptureSession;
use windows::Win32::Graphics::Dwm::DwmIsCompositionEnabled;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput6};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, MFMediaType_Video, MFShutdown, MFStartup, MFTEnumEx, MFVideoFormat_AV1,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_FRIENDLY_NAME_Attribute, MFT_REGISTER_TYPE_INFO, MF_TRANSFORM_FLAGS_Attribute, MF_VERSION,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE,
    REG_DWORD, REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor {
    Amd,
    Nvidia,
    Intel,
    Microsoft,
    Other,
}

impl GpuVendor {
    pub fn from_pci_id(vendor_id: u32) -> Self {
        match vendor_id {
            0x1002 | 0x1022 => Self::Amd,
            0x10DE => Self::Nvidia,
            0x8086 => Self::Intel,
            0x1414 => Self::Microsoft,
            _ => Self::Other,
        }
    }

    pub fn from_name(name: &str) -> Self {
        let lower = name.to_lowercase();
        if lower.contains("amd") || lower.contains("radeon") || lower.contains("amf") || lower.contains("ati ") {
            Self::Amd
        } else if lower.contains("nvidia") || lower.contains("nvenc") || lower.contains("geforce") {
            Self::Nvidia
        } else if lower.contains("intel")
            || lower.contains("qsv")
            || lower.contains("quick sync")
            || lower
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|w| w == "arc")
        {
            Self::Intel
        } else if lower.contains("microsoft") || lower.contains("warp") || lower.contains("basic render") {
            Self::Microsoft
        } else {
            Self::Other
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Amd => "AMD",
            Self::Nvidia => "NVIDIA",
            Self::Intel => "Intel",
            Self::Microsoft => "Microsoft",
            Self::Other => "Other",
        }
    }
}

#[derive(Debug, Clone)]
pub struct OsVersionInfo {
    pub major: u32,
    pub minor: u32,
    pub build: u32,
    pub is_win11: bool,
    pub supports_wda_exclude: bool,
    pub supports_wgc: bool,
    pub supports_wgc_borderless: bool,
    pub dwm_composition: bool,
}

impl Default for OsVersionInfo {
    fn default() -> Self {
        Self {
            major: 10,
            minor: 0,
            build: 0,
            is_win11: false,
            supports_wda_exclude: false,
            supports_wgc: false,
            supports_wgc_borderless: false,
            dwm_composition: true,
        }
    }
}

impl OsVersionInfo {
    pub fn display_label(&self) -> String {
        let edition = if self.is_win11 {
            "Windows 11"
        } else if self.major >= 10 {
            "Windows 10"
        } else {
            "Windows"
        };
        if self.build > 0 {
            format!("{} (Build {})", edition, self.build)
        } else {
            edition.to_string()
        }
    }
}

#[derive(Debug, Clone)]
pub struct GpuAdapterInfo {
    pub index: u32,
    pub name: String,
    pub vendor: GpuVendor,
    pub vendor_id: u32,
    pub vram_mb: u64,
    pub attached_outputs: u32,
    pub has_hdr_output: bool,
}

#[derive(Debug, Clone)]
pub struct VideoEncoderInfo {
    pub codec: VideoCodec,
    pub friendly_name: String,
    pub vendor: GpuVendor,
    pub is_hardware: bool,
    pub is_async: bool,
}

#[derive(Debug, Clone, Default)]
pub struct CodecCompatMatrix {
    pub h264_hw: bool,
    pub h264_sw: bool,
    pub hevc_hw: bool,
    pub hevc_sw: bool,
    pub av1_hw: bool,
    pub av1_sw: bool,
}

#[derive(Debug, Clone)]
pub struct CompatReport {
    pub os: OsVersionInfo,
    pub gpus: Vec<GpuAdapterInfo>,
    pub encoders: Vec<VideoEncoderInfo>,
    pub codecs: CodecCompatMatrix,
    pub mpo_disabled_by_registry: bool,
    pub media_feature_pack_missing: bool,
    pub is_portable: bool,
    pub output_dir_writable: bool,
    pub output_free_gb: Option<f64>,
}

/// Check `HKLM\SOFTWARE\Microsoft\Windows\Dwm\OverlayTestMode`: DWORD `5` indicates Multi-Plane
/// Overlay (MPO) has been disabled by user/registry (useful for diagnosing VRR + DWM stutter).
pub fn query_mpo_disabled_by_registry() -> bool {
    let subkey: Vec<u16> = "SOFTWARE\\Microsoft\\Windows\\Dwm\0".encode_utf16().collect();
    let val_name: Vec<u16> = "OverlayTestMode\0".encode_utf16().collect();
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let mut reg_type = REG_VALUE_TYPE(0);
        let mut data: u32 = 0;
        let mut data_len: u32 = std::mem::size_of::<u32>() as u32;
        let ok = RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut data_len),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        ok && reg_type == REG_DWORD && data == 5
    }
}

#[repr(C)]
struct RtlOsVersionInfoW {
    dw_os_version_info_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
    sz_csd_version: [u16; 128],
}

type FnRtlGetVersion = unsafe extern "system" fn(*mut RtlOsVersionInfoW) -> i32;

pub fn query_os_version() -> OsVersionInfo {
    let mut info = OsVersionInfo::default();
    unsafe {
        let ntdll_name: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
        if let Ok(ntdll) = GetModuleHandleW(PCWSTR(ntdll_name.as_ptr())) {
            if let Some(proc) = GetProcAddress(ntdll, windows::core::s!("RtlGetVersion")) {
                let rtl_get_version: FnRtlGetVersion = std::mem::transmute(proc);
                let mut ver = RtlOsVersionInfoW {
                    dw_os_version_info_size: std::mem::size_of::<RtlOsVersionInfoW>() as u32,
                    dw_major_version: 0,
                    dw_minor_version: 0,
                    dw_build_number: 0,
                    dw_platform_id: 0,
                    sz_csd_version: [0; 128],
                };
                if rtl_get_version(&mut ver) == 0 {
                    info.major = ver.dw_major_version;
                    info.minor = ver.dw_minor_version;
                    info.build = ver.dw_build_number;
                }
            }
        }
        info.is_win11 = info.major >= 10 && info.build >= 22000;
        info.supports_wda_exclude = info.major >= 10 && info.build >= 19041;
        info.supports_wgc_borderless = info.major >= 10 && info.build >= 20348;
        info.supports_wgc = info.major >= 10 && info.build >= 18362 && is_wgc_supported();
        info.dwm_composition = DwmIsCompositionEnabled().map(|b| b.as_bool()).unwrap_or(true);
    }
    info
}

pub fn is_wgc_supported() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

/// Returns true if any active output on the given DXGI adapter is currently in HDR mode.
pub fn is_adapter_any_output_hdr(adapter_index: u32) -> bool {
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return false;
        };
        let Ok(adapter) = factory.EnumAdapters1(adapter_index) else {
            return false;
        };
        let mut out_idx = 0u32;
        while let Ok(out) = adapter.EnumOutputs(out_idx) {
            if let Ok(od) = out.GetDesc() {
                if od.AttachedToDesktop.as_bool() {
                    if let Ok(out6) = out.cast::<IDXGIOutput6>() {
                        if let Ok(d1) = out6.GetDesc1() {
                            if d1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                                || d1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
                            {
                                return true;
                            }
                        }
                    }
                }
            }
            out_idx += 1;
        }
        false
    }
}

pub fn detect_adapter_vendor(adapter_index: u32) -> GpuVendor {
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return GpuVendor::Other;
        };
        let Ok(adapter) = factory.EnumAdapters1(adapter_index) else {
            return GpuVendor::Other;
        };
        let Ok(desc) = adapter.GetDesc1() else {
            return GpuVendor::Other;
        };
        let v = GpuVendor::from_pci_id(desc.VendorId);
        if v != GpuVendor::Other {
            v
        } else {
            let name = utf16_slice_to_string(&desc.Description);
            GpuVendor::from_name(&name)
        }
    }
}

pub fn enumerate_gpu_adapters() -> Vec<GpuAdapterInfo> {
    let mut list = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return list;
        };
        let mut idx = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(idx) {
            if let Ok(desc) = adapter.GetDesc1() {
                let name = utf16_slice_to_string(&desc.Description);
                let mut vendor = GpuVendor::from_pci_id(desc.VendorId);
                if vendor == GpuVendor::Other {
                    vendor = GpuVendor::from_name(&name);
                }
                let mut attached_outputs = 0u32;
                let mut has_hdr_output = false;
                let mut out_idx = 0u32;
                while let Ok(out) = adapter.EnumOutputs(out_idx) {
                    if let Ok(od) = out.GetDesc() {
                        if od.AttachedToDesktop.as_bool() {
                            attached_outputs += 1;
                            if let Ok(out6) = out.cast::<IDXGIOutput6>() {
                                if let Ok(d1) = out6.GetDesc1() {
                                    if d1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                                        || d1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
                                    {
                                        has_hdr_output = true;
                                    }
                                }
                            }
                        }
                    }
                    out_idx += 1;
                }
                list.push(GpuAdapterInfo {
                    index: idx,
                    name,
                    vendor,
                    vendor_id: desc.VendorId,
                    vram_mb: (desc.DedicatedVideoMemory as u64) / (1024 * 1024),
                    attached_outputs,
                    has_hdr_output,
                });
            }
            idx += 1;
        }
    }
    list
}

pub unsafe fn read_activate_friendly_name(act: &IMFActivate) -> String {
    if let Ok(len) = act.GetStringLength(&MFT_FRIENDLY_NAME_Attribute) {
        if len > 0 {
            let mut buf = vec![0u16; (len + 1) as usize];
            let mut actual = 0u32;
            if act
                .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut actual))
                .is_ok()
            {
                let end = buf.iter().position(|&c| c == 0).unwrap_or(actual as usize);
                let s = String::from_utf16_lossy(&buf[..end]).trim().to_string();
                if !s.is_empty() {
                    return s;
                }
            }
        }
    }
    "Media Foundation Encoder".to_string()
}

pub fn enumerate_video_encoders() -> Vec<VideoEncoderInfo> {
    let mut out = Vec::new();
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let mf_ok = MFStartup(MF_VERSION, 0).is_ok();
        if mf_ok {
            for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
                let subtype = match codec {
                    VideoCodec::H264 => MFVideoFormat_H264,
                    VideoCodec::Hevc => MFVideoFormat_HEVC,
                    VideoCodec::Av1 => MFVideoFormat_AV1,
                };
                let out_info = MFT_REGISTER_TYPE_INFO {
                    guidMajorType: MFMediaType_Video,
                    guidSubtype: subtype,
                };

                // Enumerate all encoder MFTs (HW + Async + Sync) and classify accurately via
                // MF_TRANSFORM_FLAGS_Attribute (Win11 Microsoft DX12 HW encoders require ASYNCMFT
                // to be included in the query bitmask, while reporting HARDWARE in their flags).
                let flags = MFT_ENUM_FLAG_HARDWARE
                    | MFT_ENUM_FLAG_ASYNCMFT
                    | MFT_ENUM_FLAG_SYNCMFT
                    | MFT_ENUM_FLAG_SORTANDFILTER;
                let mut pp_act = std::ptr::null_mut();
                let mut count = 0u32;
                if MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    flags,
                    None,
                    Some(&out_info),
                    &mut pp_act,
                    &mut count,
                )
                .is_ok()
                    && !pp_act.is_null()
                {
                    let slice = std::slice::from_raw_parts_mut(pp_act, count as usize);
                    for slot in slice.iter_mut() {
                        if let Some(act) = slot.take() {
                            let tf = act.GetUINT32(&MF_TRANSFORM_FLAGS_Attribute).unwrap_or(0);
                            let name = read_activate_friendly_name(&act);
                            let vendor = GpuVendor::from_name(&name);
                            let is_hw = (tf & (MFT_ENUM_FLAG_HARDWARE.0 as u32)) != 0
                                || name.to_ascii_lowercase().contains("dx12");
                            let is_async = (tf & (MFT_ENUM_FLAG_ASYNCMFT.0 as u32)) != 0
                                || (is_hw && (tf & (MFT_ENUM_FLAG_SYNCMFT.0 as u32)) == 0);
                            if !out.iter().any(|e: &VideoEncoderInfo| {
                                e.codec == codec && e.friendly_name.eq_ignore_ascii_case(&name)
                            }) {
                                out.push(VideoEncoderInfo {
                                    codec,
                                    friendly_name: name,
                                    vendor,
                                    is_hardware: is_hw,
                                    is_async,
                                });
                            }
                        }
                    }
                    CoTaskMemFree(Some(pp_act as *const _));
                }
            }
            let _ = MFShutdown();
        }
        if com_ok {
            CoUninitialize();
        }
    }
    out
}

/// Returns true if the current process runs with an elevated (Administrator) token.
/// Used for UIPI diagnostics (elevated games may block non-elevated RegisterHotKey/WGC).
pub fn is_current_process_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }
}

pub fn query_free_disk_gb(dir: &str) -> Option<f64> {
    let mut check = Path::new(dir).to_path_buf();
    while !check.exists() {
        if let Some(p) = check.parent() {
            if p == check {
                break;
            }
            check = p.to_path_buf();
        } else {
            break;
        }
    }
    let wide: Vec<u16> = check
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut free_avail = 0u64;
    unsafe {
        if GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free_avail), None, None).is_ok() {
            return Some(free_avail as f64 / (1024.0 * 1024.0 * 1024.0));
        }
    }
    None
}

fn check_dir_writable(dir: &str) -> bool {
    let mut check = Path::new(dir).to_path_buf();
    while !check.exists() {
        if let Some(p) = check.parent() {
            if p == check {
                break;
            }
            check = p.to_path_buf();
        } else {
            break;
        }
    }
    // Note: on Windows NTFS, FILE_ATTRIBUTE_READONLY on directories is used by Explorer for
    // desktop.ini icons and does NOT indicate a read-only folder; check directory existence only
    // to keep diagnostics strictly zero-disk-write.
    check.is_dir()
}

pub fn probe_system_compat(output_dir: &str) -> CompatReport {
    let os = query_os_version();
    let gpus = enumerate_gpu_adapters();
    let encoders = enumerate_video_encoders();
    let mut codecs = CodecCompatMatrix::default();
    for e in &encoders {
        match (e.codec, e.is_hardware) {
            (VideoCodec::H264, true) => codecs.h264_hw = true,
            (VideoCodec::H264, false) => codecs.h264_sw = true,
            (VideoCodec::Hevc, true) => codecs.hevc_hw = true,
            (VideoCodec::Hevc, false) => codecs.hevc_sw = true,
            (VideoCodec::Av1, true) => codecs.av1_hw = true,
            (VideoCodec::Av1, false) => codecs.av1_sw = true,
        }
    }
    let mpo_disabled_by_registry = query_mpo_disabled_by_registry();
    // On Windows N / KN editions without the Media Feature Pack, even the built-in Microsoft
    // H.264 Software Encoder MFT is absent and Media Foundation encoding cannot run.
    let media_feature_pack_missing = !codecs.h264_hw && !codecs.h264_sw;
    CompatReport {
        os,
        gpus,
        encoders,
        codecs,
        mpo_disabled_by_registry,
        media_feature_pack_missing,
        is_portable: config::is_portable_mode(),
        output_dir_writable: check_dir_writable(output_dir),
        output_free_gb: query_free_disk_gb(output_dir),
    }
}

impl CompatReport {
    pub fn format_text_report(
        &self,
        lang: ResolvedLang,
        active_backend: &str,
        active_encoder: &str,
        output_dir: &str,
    ) -> String {
        let mut s = String::new();
        s.push_str("=== ReplayRS System Compatibility Report ===\n");
        let arch_label = match std::env::consts::ARCH {
            "x86_64" => "x64 (x86_64)",
            "x86" => "x86 (32-bit)",
            "aarch64" => "ARM64",
            other => other,
        };
        s.push_str(&format!(
            "App Version: {} ({})\n",
            env!("CARGO_PKG_VERSION"),
            arch_label
        ));
        s.push_str(&format!("UI Language: {} ({})\n", lang.native_name(), lang.iso_code()));
        let (pl_sup, pl_24h2) = crate::audio::process_loopback_supported_build();
        let pl_status = if pl_24h2 {
            "Win11_24H2+_Official"
        } else if pl_sup {
            "Legacy_With_OBS8064_Guard"
        } else {
            "Unsupported(<20348)"
        };
        s.push_str(&format!(
            "OS: {} | WDA_Exclude={} | WGC={} | WGC_Borderless={} | DWM={} | MPO={} | ProcessLoopback={}\n",
            self.os.display_label(),
            self.os.supports_wda_exclude,
            self.os.supports_wgc,
            self.os.supports_wgc_borderless,
            self.os.dwm_composition,
            if self.mpo_disabled_by_registry {
                "Disabled (OverlayTestMode=5)"
            } else {
                "Enabled (Default)"
            },
            pl_status
        ));
        if self.media_feature_pack_missing {
            s.push_str(
                "WARNING: Media Feature Pack appears missing (no H.264 HW/SW Media Foundation encoder found; required on Windows N/KN editions)\n",
            );
        }
        s.push_str(&format!(
            "Storage Mode: {}\n",
            if self.is_portable {
                "Portable"
            } else {
                "Standard (%APPDATA%\\ReplayRS)"
            }
        ));
        let elevated = is_current_process_elevated();
        s.push_str(&format!(
            "Elevation (UIPI): {} ({})\n",
            if elevated { "Administrator" } else { "Standard User" },
            if elevated {
                "can capture & receive hotkeys over elevated games"
            } else {
                "elevated games may require running ReplayRS as Administrator for hotkeys/WGC"
            }
        ));
        if !active_backend.is_empty() || !active_encoder.is_empty() {
            s.push_str(&format!(
                "Active Pipeline: Capture={} | Encoder={}\n",
                active_backend, active_encoder
            ));
        }
        s.push_str(&format!(
            "Output Dir: {} (accessible={}, free={})\n",
            output_dir,
            self.output_dir_writable,
            self.output_free_gb
                .map(|g| format!("{:.1} GB", g))
                .unwrap_or_else(|| "N/A".to_string())
        ));
        s.push_str("GPUs:\n");
        for g in &self.gpus {
            s.push_str(&format!(
                "  - [{}] {} (Vendor={}, PCI=0x{:04X}, VRAM={}MB, Displays={}, HDR={})\n",
                g.index,
                g.name,
                g.vendor.label(),
                g.vendor_id,
                g.vram_mb,
                g.attached_outputs,
                g.has_hdr_output
            ));
        }
        s.push_str("Video Encoders (Media Foundation):\n");
        for e in &self.encoders {
            s.push_str(&format!(
                "  - [{}] {} ({}, {}, {})\n",
                e.codec.short_name(),
                e.friendly_name,
                if e.is_hardware { "HW" } else { "SW/CPU" },
                if e.is_async { "Async" } else { "Sync" },
                e.vendor.label()
            ));
        }
        s
    }
}

fn utf16_slice_to_string(slice: &[u16]) -> String {
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_detection_covers_major_gpu_brands() {
        assert_eq!(GpuVendor::from_pci_id(0x1002), GpuVendor::Amd);
        assert_eq!(GpuVendor::from_pci_id(0x10DE), GpuVendor::Nvidia);
        assert_eq!(GpuVendor::from_pci_id(0x8086), GpuVendor::Intel);
        assert_eq!(GpuVendor::from_pci_id(0x1414), GpuVendor::Microsoft);
        assert_eq!(GpuVendor::from_name("NVIDIA HEVC Encoder MFT"), GpuVendor::Nvidia);
        assert_eq!(GpuVendor::from_name("AMDh265Encoder"), GpuVendor::Amd);
        assert_eq!(GpuVendor::from_name("Intel Quick Sync Video H.264 Encoder MFT"), GpuVendor::Intel);
        assert_eq!(GpuVendor::from_name("Intel Arc A770"), GpuVendor::Intel);
        assert_eq!(GpuVendor::from_name("Generic Arch Encoder"), GpuVendor::Other);
        assert_eq!(GpuVendor::from_name("H264 Encoder MFT"), GpuVendor::Other);
    }

    #[test]
    fn os_version_probe_returns_valid_windows_build() {
        let os = query_os_version();
        assert!(os.major >= 10);
        assert!(os.build >= 10240);
    }
}
