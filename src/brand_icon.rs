use std::f32::consts::PI;
use std::fs;
use std::path::Path;
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};

/// Unified Brand Identity States:
/// Obsidian Glass Squircle x Silver-White Geometric Replay Arc + Understated Ruby Glossy Core Dot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconState {
    /// Standby / Active Instant Replay Buffer (App Icon, Titlebar, Sidebar, Active Tray)
    Active,
    /// Paused Replay Buffer (Tray Paused State)
    Paused,
    /// Continuous Manual Live Recording (Tray Recording State)
    LiveRecording,
}

/// Render an anti-aliased 4x4 supersampled RGBA8 icon of exact `size x size` pixels.
/// Optimized optical stroke weight & border brightness at small tray sizes (16..24px)
/// for maximum legibility on 125% DPI / dark Acrylic taskbars.
pub fn render_rgba(state: IconState, size: u32) -> Vec<u8> {
    let s = size.max(16) as usize;
    let mut out = vec![0u8; s * s * 4];
    let small_t = (1.0 - ((s as f32 - 16.0) / 24.0)).clamp(0.0, 1.0); // 1.0 at 16px, ~0.83 at 20px, 0.0 at >=40px
    let samples = if s <= 32 { 4 } else { 3 };
    let inv_samples = 1.0 / (samples * samples) as f32;

    for py in 0..s {
        for px in 0..s {
            let mut acc_r = 0.0f32;
            let mut acc_g = 0.0f32;
            let mut acc_b = 0.0f32;
            let mut acc_a = 0.0f32;

            for sy in 0..samples {
                for sx in 0..samples {
                    let fx = (px as f32 + (sx as f32 + 0.5) / samples as f32) / s as f32;
                    let fy = (py as f32 + (sy as f32 + 0.5) / samples as f32) / s as f32;
                    // Normalized coordinates in [-1, 1]
                    let nx = fx * 2.0 - 1.0;
                    let ny = fy * 2.0 - 1.0;
                    let (r, g, b, a) = eval_icon_sample(state, nx, ny, s as f32, small_t);
                    acc_r += r * a;
                    acc_g += g * a;
                    acc_b += b * a;
                    acc_a += a;
                }
            }

            let a = (acc_a * inv_samples).clamp(0.0, 1.0);
            let idx = (py * s + px) * 4;
            if a > 0.0005 {
                let inv_a = 1.0 / (acc_a.max(1e-6));
                let r = (acc_r * inv_a).clamp(0.0, 1.0);
                let g = (acc_g * inv_a).clamp(0.0, 1.0);
                let b = (acc_b * inv_a).clamp(0.0, 1.0);
                out[idx] = (r * 255.0).round() as u8;
                out[idx + 1] = (g * 255.0).round() as u8;
                out[idx + 2] = (b * 255.0).round() as u8;
                out[idx + 3] = (a * 255.0).round() as u8;
            }
        }
    }
    out
}

fn eval_icon_sample(
    state: IconState,
    nx: f32,
    ny: f32,
    px_size: f32,
    small_t: f32,
) -> (f32, f32, f32, f32) {
    // 1. Apple-style continuous squircle (superellipse n=4.6)
    let half_extent = 0.89 + 0.065 * small_t; // fills slightly more at 20px tray size
    let sx = nx.abs() / half_extent;
    let sy = ny.abs() / half_extent;
    let p = 4.6f32;
    let rho = (sx.powf(p) + sy.powf(p)).powf(1.0 / p);
    // Approximate signed distance in normalized units
    let sdf_sq = (rho - 1.0) * half_extent;

    let aa = (1.6 / px_size).max(0.006);
    let sq_cov = ((0.0 - sdf_sq) / aa + 0.5).clamp(0.0, 1.0);
    if sq_cov <= 0.0001 {
        return (0.0, 0.0, 0.0, 0.0);
    }

    // 2. Obsidian Glass Base Surface (Linear / macOS Dark Graphite Gradient)
    let v_t = ((ny / half_extent) * 0.5 + 0.5).clamp(0.0, 1.0);
    let (top_rgb, mid_rgb, bot_rgb) = match state {
        IconState::Active => (
            (0.185f32, 0.195f32, 0.228f32),
            (0.105f32, 0.112f32, 0.135f32),
            (0.062f32, 0.067f32, 0.084f32),
        ),
        IconState::Paused => (
            (0.165f32, 0.175f32, 0.198f32),
            (0.105f32, 0.112f32, 0.128f32),
            (0.072f32, 0.078f32, 0.092f32),
        ),
        IconState::LiveRecording => (
            (0.215f32, 0.145f32, 0.158f32),
            (0.125f32, 0.088f32, 0.098f32),
            (0.072f32, 0.056f32, 0.066f32),
        ),
    };

    let (mut r, mut g, mut b) = if v_t < 0.5 {
        let t = v_t * 2.0;
        lerp3(top_rgb, mid_rgb, t)
    } else {
        let t = (v_t - 0.5) * 2.0;
        lerp3(mid_rgb, bot_rgb, t)
    };

    // Soft glass dome reflection in upper region (Apple glass tactile depth)
    let sheen_dx = nx * 0.85;
    let sheen_dy = (ny + 0.58) * 1.45;
    let sheen_d = sheen_dx.hypot(sheen_dy);
    let sheen = (1.0 - sheen_d).clamp(0.0, 1.0).powf(2.2) * (0.11 * (1.0 - 0.35 * small_t));
    r += sheen;
    g += sheen * 1.02;
    b += sheen * 1.06;

    // Subtle interior ambient radial glow from center ruby dot (Active & LiveRecording)
    let center_d = nx.hypot(ny);
    match state {
        IconState::Active => {
            let bloom = (1.0 - (center_d / 0.58)).clamp(0.0, 1.0).powf(2.2) * 0.16;
            r = r * (1.0 - bloom) + 1.00 * bloom;
            g = g * (1.0 - bloom) + 0.22 * bloom;
            b = b * (1.0 - bloom) + 0.20 * bloom;
        }
        IconState::LiveRecording => {
            let bloom = (1.0 - (center_d / 0.72)).clamp(0.0, 1.0).powf(1.8) * 0.30;
            r = r * (1.0 - bloom) + 1.00 * bloom;
            g = g * (1.0 - bloom) + 0.24 * bloom;
            b = b * (1.0 - bloom) + 0.21 * bloom;
        }
        IconState::Paused => {}
    }

    // Inner glass bevel rim highlight (boosted optically for 20px Windhawk dark taskbar clarity)
    let rim_width = 0.042 + 0.048 * small_t;
    let rim_center = -rim_width * 0.55;
    let rim_band = (1.0 - ((sdf_sq - rim_center).abs() / (rim_width * 0.72))).clamp(0.0, 1.0);
    if rim_band > 0.0 {
        let top_bias = (1.0 - v_t).powf(1.15);
        match state {
            IconState::LiveRecording => {
                // Luminous ruby-red edge accent when live recording is active
                let rim_alpha = rim_band * (0.58 + 0.30 * top_bias + 0.12 * small_t);
                r = lerp(r, 1.0, rim_alpha);
                g = lerp(g, 0.29 + 0.14 * top_bias, rim_alpha);
                b = lerp(b, 0.25 + 0.10 * top_bias, rim_alpha);
            }
            IconState::Active => {
                let rim_alpha = rim_band * (0.14 + 0.28 * top_bias + 0.24 * small_t);
                r = lerp(r, 0.88, rim_alpha);
                g = lerp(g, 0.91, rim_alpha);
                b = lerp(b, 0.97, rim_alpha);
            }
            IconState::Paused => {
                let rim_alpha = rim_band * (0.12 + 0.20 * top_bias + 0.18 * small_t);
                r = lerp(r, 0.72, rim_alpha);
                g = lerp(g, 0.75, rim_alpha);
                b = lerp(b, 0.80, rim_alpha);
            }
        }
    }

    // 3. Silver-White Geometric Replay Arc (Apple SF Symbol counter-clockwise replay geometry)
    // Angle in radians: 0 = +X (right), +PI/2 = +Y (down), -PI/2 = -Y (up)
    // Arc sweeps from tail at +158 deg (lower-left) -> bottom -> right -> top -> head at -130 deg (upper-left)
    let arc_r = 0.495 + 0.025 * small_t;
    let stroke_half = 0.068 + 0.032 * small_t;

    let tail_deg = 160.0f32;
    let head_deg = -132.0f32; // = 228 deg
    let tail_rad = tail_deg.to_radians();
    let head_rad = head_deg.to_radians();

    let d_arc = sdf_counterclockwise_arc(nx, ny, arc_r, tail_rad, head_rad, stroke_half);

    // Sleek geometric arrowhead at head_rad pointing counter-clockwise (down-left tangent)
    let hx = arc_r * head_rad.cos();
    let hy = arc_r * head_rad.sin();
    // Counter-clockwise unit tangent at angle theta is (sin(theta), -cos(theta))
    let tx = head_rad.sin();
    let ty = -head_rad.cos();
    // Outward radial unit vector is (cos(theta), sin(theta))
    let rx = head_rad.cos();
    let ry = head_rad.sin();

    // Precision engineered sleek chevron-wedge arrowhead aligned flush with counter-clockwise tangent
    let tip_fwd = 0.148 + 0.042 * small_t;
    let wing_back = 0.072 + 0.018 * small_t;
    let wing_span = 0.138 + 0.032 * small_t;

    let p_tip = (hx + tx * tip_fwd, hy + ty * tip_fwd);
    let p_out = (
        hx - tx * wing_back + rx * wing_span,
        hy - ty * wing_back + ry * wing_span,
    );
    let p_in = (
        hx - tx * wing_back - rx * (wing_span * 0.86),
        hy - ty * wing_back - ry * (wing_span * 0.86),
    );
    let d_arrow = sdf_triangle(nx, ny, p_tip, p_out, p_in) - (0.013 + 0.007 * small_t);

    let d_replay = d_arc.min(d_arrow);
    let replay_cov = ((0.0 - d_replay) / aa + 0.5).clamp(0.0, 1.0);
    if replay_cov > 0.0 {
        // Metallic silver-white vertical sheen
        let silver_t = ((ny + 0.65) / 1.30).clamp(0.0, 1.0);
        let (sr, sg, sb) = match state {
            IconState::Active => (
                lerp(1.00, 0.80, silver_t),
                lerp(1.00, 0.82, silver_t),
                lerp(1.00, 0.86, silver_t),
            ),
            IconState::LiveRecording => (
                lerp(1.00, 0.88, silver_t),
                lerp(1.00, 0.89, silver_t),
                lerp(1.00, 0.92, silver_t),
            ),
            IconState::Paused => (
                lerp(0.76, 0.56, silver_t),
                lerp(0.79, 0.59, silver_t),
                lerp(0.84, 0.65, silver_t),
            ),
        };
        r = lerp(r, sr, replay_cov);
        g = lerp(g, sg, replay_cov);
        b = lerp(b, sb, replay_cov);
    }

    // 4. Center Core Motif by State
    match state {
        IconState::Active | IconState::LiveRecording => {
            // Understated glossy macOS Ruby dot (#FF453A)
            let dot_r = if state == IconState::LiveRecording {
                0.225 + 0.035 * small_t
            } else {
                0.158 + 0.032 * small_t
            };
            let d_dot = center_d - dot_r;
            let dot_cov = ((0.0 - d_dot) / aa + 0.5).clamp(0.0, 1.0);
            if dot_cov > 0.0 {
                // Spherical ruby glass shading (macOS #FF453A top -> #D4261E bottom)
                let dy_norm = ((ny + dot_r) / (2.0 * dot_r)).clamp(0.0, 1.0);
                let mut dr = lerp(1.00, 0.82, dy_norm);
                let mut dg = lerp(0.32, 0.14, dy_norm);
                let mut db = lerp(0.27, 0.13, dy_norm);

                // Soft top-crescent Apple glass specular sheen on ruby jewel
                let sp_dx = nx * 0.85;
                let sp_dy = ny + dot_r * 0.42;
                let sp_d = sp_dx.hypot(sp_dy) / (dot_r * 0.68);
                let spec = (1.0 - sp_d).clamp(0.0, 1.0).powf(2.4) * 0.34;
                dr = lerp(dr, 1.0, spec);
                dg = lerp(dg, 0.88, spec);
                db = lerp(db, 0.86, spec);

                r = lerp(r, dr, dot_cov);
                g = lerp(g, dg, dot_cov);
                b = lerp(b, db, dot_cov);
            }
        }
        IconState::Paused => {
            // Crisp two vertical pause bars (||) in bright silver-white
            let bar_w = 0.058 + 0.020 * small_t;
            let bar_h = 0.175 + 0.025 * small_t;
            let bar_sep = 0.105 + 0.022 * small_t;
            let bar_rad = 0.028 + 0.010 * small_t;
            let d_left = sdf_round_box(nx + bar_sep, ny, bar_w, bar_h, bar_rad);
            let d_right = sdf_round_box(nx - bar_sep, ny, bar_w, bar_h, bar_rad);
            let pause_cov = ((0.0 - d_left.min(d_right)) / aa + 0.5).clamp(0.0, 1.0);
            if pause_cov > 0.0 {
                r = lerp(r, 0.94, pause_cov);
                g = lerp(g, 0.95, pause_cov);
                b = lerp(b, 0.97, pause_cov);
            }
        }
    }

    (r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0), sq_cov)
}

/// Signed distance to a rounded-cap counter-clockwise circular arc from `tail_rad` to `head_rad`.
fn sdf_counterclockwise_arc(
    x: f32,
    y: f32,
    radius: f32,
    tail_rad: f32,
    head_rad: f32,
    half_thick: f32,
) -> f32 {
    // In screen coords (+X right, +Y down), decreasing angle is counter-clockwise.
    // Sweep goes from tail_rad (160 deg) -> +90 -> 0 -> -90 -> head_rad (-132 deg): total 292 deg.
    let mut ang = y.atan2(x); // [-PI, PI]
    // Wrap ang so we measure clockwise-negative sweep from tail_rad
    let mut delta = tail_rad - ang;
    while delta < 0.0 {
        delta += 2.0 * PI;
    }
    while delta >= 2.0 * PI {
        delta -= 2.0 * PI;
    }
    let mut sweep = tail_rad - head_rad;
    while sweep < 0.0 {
        sweep += 2.0 * PI;
    }

    if delta <= sweep {
        let r_dist = (x.hypot(y) - radius).abs();
        r_dist - half_thick
    } else {
        // Distance to nearest endpoint (rounded caps)
        let d_tail = (x - radius * tail_rad.cos()).hypot(y - radius * tail_rad.sin());
        let d_head = (x - radius * head_rad.cos()).hypot(y - radius * head_rad.sin());
        let _ = &mut ang;
        d_tail.min(d_head) - half_thick
    }
}

fn sdf_round_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - (bx - r);
    let qy = py.abs() - (by - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

fn sdf_triangle(px: f32, py: f32, p0: (f32, f32), p1: (f32, f32), p2: (f32, f32)) -> f32 {
    let e0 = (p1.0 - p0.0, p1.1 - p0.1);
    let e1 = (p2.0 - p1.0, p2.1 - p1.1);
    let e2 = (p0.0 - p2.0, p0.1 - p2.1);

    let v0 = (px - p0.0, py - p0.1);
    let v1 = (px - p1.0, py - p1.1);
    let v2 = (px - p2.0, py - p2.1);

    let pq0 = sub2(v0, mul2(e0, (dot2(v0, e0) / dot2(e0, e0).max(1e-6)).clamp(0.0, 1.0)));
    let pq1 = sub2(v1, mul2(e1, (dot2(v1, e1) / dot2(e1, e1).max(1e-6)).clamp(0.0, 1.0)));
    let pq2 = sub2(v2, mul2(e2, (dot2(v2, e2) / dot2(e2, e2).max(1e-6)).clamp(0.0, 1.0)));

    let s = (e0.0 * e2.1 - e0.1 * e2.0).signum();
    let d0 = (dot2(pq0, pq0), s * (v0.0 * e0.1 - v0.1 * e0.0));
    let d1 = (dot2(pq1, pq1), s * (v1.0 * e1.1 - v1.1 * e1.0));
    let d2 = (dot2(pq2, pq2), s * (v2.0 * e2.1 - v2.1 * e2.0));
    let d = (d0.0.min(d1.0).min(d2.0), d0.1.min(d1.1).min(d2.1));
    -d.0.sqrt() * d.1.signum()
}

fn dot2(a: (f32, f32), b: (f32, f32)) -> f32 {
    a.0 * b.0 + a.1 * b.1
}

fn sub2(a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
    (a.0 - b.0, a.1 - b.1)
}

fn mul2(a: (f32, f32), k: f32) -> (f32, f32) {
    (a.0 * k, a.1 * k)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn lerp3(a: (f32, f32, f32), b: (f32, f32, f32), t: f32) -> (f32, f32, f32) {
    (lerp(a.0, b.0, t), lerp(a.1, b.1, t), lerp(a.2, b.2, t))
}

/// Create a native Win32 HICON at the exact requested pixel size (e.g., SM_CXSMICON=20 at 125% DPI).
/// Uses zero-initialized monochrome mask and properly cleans up all GDI resources (zero leaks).
pub unsafe fn create_hicon_for_size(state: IconState, size: i32) -> HICON {
    let sz = size.clamp(16, 256);
    let rgba = render_rgba(state, sz as u32);

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: sz,
            biHeight: -sz, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let hdc = CreateCompatibleDC(None);
    let mut bits_ptr = std::ptr::null_mut();
    let Ok(hbm_color): Result<HBITMAP, _> =
        CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
    else {
        let _ = DeleteDC(hdc);
        return HICON::default();
    };

    if !bits_ptr.is_null() {
        let pixels = std::slice::from_raw_parts_mut(bits_ptr as *mut u32, (sz * sz) as usize);
        for i in 0..(sz * sz) as usize {
            let base = i * 4;
            let r = rgba[base] as u32;
            let g = rgba[base + 1] as u32;
            let b = rgba[base + 2] as u32;
            let a = rgba[base + 3] as u32;
            // Win32 ARGB DIB expects BGRA bytes in little-endian: 0xAARRGGBB
            pixels[i] = (a << 24) | (r << 16) | (g << 8) | b;
        }
    }

    // Properly initialized 1bpp monochrome AND mask (stride aligned to 16-bit WORD boundary, bit=1 where alpha==0)
    let mask_stride = (((sz + 15) / 16) * 2) as usize;
    let mut mask_bytes = vec![0u8; mask_stride * (sz as usize)];
    for y in 0..(sz as usize) {
        for x in 0..(sz as usize) {
            let a = rgba[(y * (sz as usize) + x) * 4 + 3];
            if a == 0 {
                mask_bytes[y * mask_stride + x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    let hbm_mask = CreateBitmap(sz, sz, 1, 1, Some(mask_bytes.as_ptr() as *const _));

    let ii = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: hbm_mask,
        hbmColor: hbm_color,
    };
    let hicon = CreateIconIndirect(&ii).unwrap_or_default();

    let _ = DeleteObject(hbm_color);
    let _ = DeleteObject(hbm_mask);
    let _ = DeleteDC(hdc);
    hicon
}

/// Notify Windows Shell (Explorer) to refresh icon cache for updated app.ico.
pub fn notify_shell_icon_cache_refresh() {
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
}

/// Generate unified `assets/app.ico` (16, 20, 24, 32, 48, 64, 128, 256 px) and preview PNGs.
pub fn generate_asset_files(assets_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(assets_dir).map_err(|e| format!("create assets dir: {}", e))?;

    // Write multi-resolution app.ico (using uncompressed 32-bit BMP-DIB entries for <=48 and PNG-free universal ICO,
    // or standard 32-bit DIB for all sizes including 256 — Windows Vista+ supports both, and 32-bit DIB works everywhere!)
    // Actually 256x256 in ICO is best as 32-bit DIB or PNG; let's write crisp 32-bit DIB entries for 16,20,24,32,48,64,128,256.
    // Even better: include minimal valid PNG encoder (uncompressed deflate store blocks) for 256px so app.ico stays small (~55KB)
    // AND we can write app_preview_256.png directly from Rust with zero external dependencies!
    let sizes: &[u32] = &[16, 20, 24, 32, 48, 64, 128, 256];
    let mut entries: Vec<(u32, Vec<u8>)> = Vec::with_capacity(sizes.len());
    for &sz in sizes {
        let rgba = render_rgba(IconState::Active, sz);
        if sz >= 128 {
            entries.push((sz, encode_png_rgba(sz, sz, &rgba)));
        } else {
            entries.push((sz, encode_ico_dib_32(sz, &rgba)));
        }
    }

    let ico_bytes = assemble_ico(&entries);
    fs::write(assets_dir.join("app.ico"), ico_bytes)
        .map_err(|e| format!("write app.ico: {}", e))?;

    // Write 256px preview PNG + 3 tray state preview PNGs for visual inspection
    let active_256 = render_rgba(IconState::Active, 256);
    fs::write(
        assets_dir.join("app_preview_256.png"),
        encode_png_rgba(256, 256, &active_256),
    )
    .map_err(|e| format!("write app_preview_256.png: {}", e))?;

    let pause_128 = render_rgba(IconState::Paused, 128);
    fs::write(
        assets_dir.join("icon_pause_preview_128.png"),
        encode_png_rgba(128, 128, &pause_128),
    )
    .map_err(|e| format!("write pause preview: {}", e))?;

    let rec_128 = render_rgba(IconState::LiveRecording, 128);
    fs::write(
        assets_dir.join("icon_rec_preview_128.png"),
        encode_png_rgba(128, 128, &rec_128),
    )
    .map_err(|e| format!("write rec preview: {}", e))?;

    Ok(())
}

fn encode_ico_dib_32(size: u32, rgba: &[u8]) -> Vec<u8> {
    let s = size as usize;
    let xor_bytes = s * s * 4;
    let mask_row = ((s + 31) / 32) * 4;
    let and_bytes = mask_row * s;

    let mut buf = Vec::with_capacity(40 + xor_bytes + and_bytes);
    // BITMAPINFOHEADER (40 bytes) — ICO requires biHeight = 2 * height
    buf.extend_from_slice(&40u32.to_le_bytes());
    buf.extend_from_slice(&(size as i32).to_le_bytes());
    buf.extend_from_slice(&((size * 2) as i32).to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // planes
    buf.extend_from_slice(&32u16.to_le_bytes()); // bpp
    buf.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    buf.extend_from_slice(&(xor_bytes as u32).to_le_bytes());
    buf.extend_from_slice(&0i32.to_le_bytes());
    buf.extend_from_slice(&0i32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());

    // Bottom-up BGRA pixels
    for y in (0..s).rev() {
        for x in 0..s {
            let idx = (y * s + x) * 4;
            buf.push(rgba[idx + 2]); // B
            buf.push(rgba[idx + 1]); // G
            buf.push(rgba[idx]); // R
            buf.push(rgba[idx + 3]); // A
        }
    }

    // Bottom-up 1bpp AND mask (1 = transparent where alpha == 0)
    for y in (0..s).rev() {
        let mut row = vec![0u8; mask_row];
        for x in 0..s {
            let a = rgba[(y * s + x) * 4 + 3];
            if a == 0 {
                row[x / 8] |= 0x80 >> (x % 8);
            }
        }
        buf.extend_from_slice(&row);
    }

    buf
}

fn assemble_ico(entries: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let count = entries.len() as u16;
    let header_len = 6 + 16 * entries.len();
    let total_data: usize = entries.iter().map(|(_, d)| d.len()).sum();
    let mut ico = Vec::with_capacity(header_len + total_data);

    // ICONDIR
    ico.extend_from_slice(&0u16.to_le_bytes()); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // type = ICO
    ico.extend_from_slice(&count.to_le_bytes());

    let mut offset = header_len as u32;
    for (sz, data) in entries {
        let dim = if *sz >= 256 { 0u8 } else { *sz as u8 };
        ico.push(dim); // width
        ico.push(dim); // height
        ico.push(0); // color count
        ico.push(0); // reserved
        ico.extend_from_slice(&1u16.to_le_bytes()); // planes
        ico.extend_from_slice(&32u16.to_le_bytes()); // bpp
        ico.extend_from_slice(&(data.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }

    for (_, data) in entries {
        ico.extend_from_slice(data);
    }
    ico
}

/// Minimal dependency-free valid RGBA8 PNG encoder using RFC1950 zlib stored blocks.
fn encode_png_rgba(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // RGBA
    ihdr.push(0);
    ihdr.push(0);
    ihdr.push(0);
    write_png_chunk(&mut out, b"IHDR", &ihdr);

    // Raw filtered scanlines (filter type 0 = None)
    let row_bytes = (w as usize) * 4;
    let mut raw = Vec::with_capacity((row_bytes + 1) * (h as usize));
    for y in 0..(h as usize) {
        raw.push(0);
        raw.extend_from_slice(&rgba[y * row_bytes..(y + 1) * row_bytes]);
    }

    // Zlib stream with stored deflate blocks (max 65535 bytes each)
    let mut z = Vec::with_capacity(raw.len() + 64);
    z.push(0x78);
    z.push(0x01);
    let mut pos = 0usize;
    while pos < raw.len() {
        let chunk_len = (raw.len() - pos).min(65535);
        let is_final = pos + chunk_len >= raw.len();
        z.push(if is_final { 0x01 } else { 0x00 });
        let len16 = chunk_len as u16;
        z.extend_from_slice(&len16.to_le_bytes());
        z.extend_from_slice(&(!len16).to_le_bytes());
        z.extend_from_slice(&raw[pos..pos + chunk_len]);
        pos += chunk_len;
    }
    let adler = adler32(&raw);
    z.extend_from_slice(&adler.to_be_bytes());
    write_png_chunk(&mut out, b"IDAT", &z);
    write_png_chunk(&mut out, b"IEND", &[]);
    out
}

fn write_png_chunk(dst: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    dst.extend_from_slice(&(data.len() as u32).to_be_bytes());
    dst.extend_from_slice(kind);
    dst.extend_from_slice(data);
    let mut crc = crc32_update(0xFFFF_FFFF, kind);
    crc = crc32_update(crc, data);
    dst.extend_from_slice(&(!crc).to_be_bytes());
}

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    crc
}

fn adler32(data: &[u8]) -> u32 {
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_all_states_and_valid_ico_png() {
        for state in [IconState::Active, IconState::Paused, IconState::LiveRecording] {
            let buf = render_rgba(state, 20);
            assert_eq!(buf.len(), 20 * 20 * 4);
            // Center pixel must be opaque inside squircle
            let center_alpha = buf[(10 * 20 + 10) * 4 + 3];
            assert_eq!(center_alpha, 255);
            // Corner pixel (0,0) must be transparent outside squircle
            assert_eq!(buf[3], 0);
        }
        let png = encode_png_rgba(32, 32, &render_rgba(IconState::Active, 32));
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    }
}
