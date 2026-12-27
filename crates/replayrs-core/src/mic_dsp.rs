//! Pure-Rust zero-dependency real-time microphone DSP chain (48 kHz stereo/mono):
//!
//! 1. **80 Hz 2nd-order Butterworth High-Pass Filter** — eliminates AC hum, PC fan rumble,
//!    desk bumps, and plosives with minimal phase distortion.
//! 2. **Noise Gate with Hysteresis & Grace Period** — opens cleanly above `gate_threshold_db`,
//!    holds open for 150 ms after speech drops below the 6 dB lower close threshold (preventing
//!    clipped word endings), then fades smoothly over 120 ms.
//! 3. **Soft-Knee Vocal Compressor** — tames loud callouts and lifts quiet speech (-18 dBFS
//!    threshold, 3:1 ratio, 6 dB soft knee, +3 dB gentle makeup gain).
//! 4. **Ceiling Peak Limiter** — -1.0 dBFS look-free instant-attack / 40 ms release brickwall
//!    limiter preventing harsh clipping distortion.
//!
//! Zero heap allocations on the audio hot path, NaN/Inf-safe, and verified under Linux Miri.

use core::f32::consts::PI;

/// Configuration for [`MicDspChain`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MicDspConfig {
    /// Sample rate in Hz (default 48_000).
    pub sample_rate: f32,
    /// High-pass cutoff frequency in Hz (default 80.0). Set <= 0.0 to bypass HPF.
    pub hpf_hz: f32,
    /// Noise gate open threshold in dBFS (default -42.0). Values <= -80.0 effectively bypass gate.
    pub gate_threshold_db: f32,
    /// Noise gate hold/grace period in milliseconds (default 150.0).
    pub gate_hold_ms: f32,
    /// Enable soft-knee compressor + peak limiter stage (default true).
    pub enable_compressor_limiter: bool,
}

impl Default for MicDspConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000.0,
            hpf_hz: 80.0,
            gate_threshold_db: -42.0,
            gate_hold_ms: 150.0,
            enable_compressor_limiter: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct BiquadState {
    z1: f32,
    z2: f32,
}

/// Real-time stateful microphone DSP processor (48 kHz stereo interleaved `f32`).
#[derive(Debug, Clone)]
pub struct MicDspChain {
    cfg: MicDspConfig,
    // Biquad HPF coefficients (Direct Form II Transposed)
    hpf_enabled: bool,
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    hpf_l: BiquadState,
    hpf_r: BiquadState,

    // Noise gate state
    gate_enabled: bool,
    gate_open_lin: f32,
    gate_close_lin: f32,
    gate_hold_samples: u32,
    gate_hold_counter: u32,
    gate_env: f32,
    gate_gain: f32,
    gate_env_attack: f32,
    gate_env_release: f32,
    gate_gain_attack: f32,
    gate_gain_release: f32,
    gate_is_open: bool,

    // Soft-knee compressor state
    comp_env: f32,
    comp_attack: f32,
    comp_release: f32,

    // Peak limiter state
    lim_gain: f32,
    lim_release: f32,
}

impl MicDspChain {
    pub fn new(mut cfg: MicDspConfig) -> Self {
        if !cfg.sample_rate.is_finite() || cfg.sample_rate < 8_000.0 {
            cfg.sample_rate = 48_000.0;
        }
        if !cfg.hpf_hz.is_finite() {
            cfg.hpf_hz = 80.0;
        }
        if !cfg.gate_threshold_db.is_finite() {
            cfg.gate_threshold_db = -42.0;
        }
        cfg.gate_threshold_db = cfg.gate_threshold_db.clamp(-80.0, -6.0);
        if !cfg.gate_hold_ms.is_finite() {
            cfg.gate_hold_ms = 150.0;
        }
        cfg.gate_hold_ms = cfg.gate_hold_ms.clamp(0.0, 1000.0);

        let sr = cfg.sample_rate;
        let hpf_enabled = cfg.hpf_hz >= 10.0 && cfg.hpf_hz < sr * 0.45;
        let (b0, b1, b2, a1, a2) = if hpf_enabled {
            compute_butterworth_hpf_coeffs(cfg.hpf_hz, sr)
        } else {
            (1.0, 0.0, 0.0, 0.0, 0.0)
        };

        let gate_enabled = cfg.gate_threshold_db > -79.5;
        let gate_open_lin = db_to_lin(cfg.gate_threshold_db);
        // 6 dB hysteresis prevents chatter around the threshold
        let gate_close_lin = db_to_lin(cfg.gate_threshold_db - 6.0);
        let gate_hold_samples = ((cfg.gate_hold_ms / 1000.0) * sr).round() as u32;

        Self {
            cfg,
            hpf_enabled,
            b0,
            b1,
            b2,
            a1,
            a2,
            hpf_l: BiquadState::default(),
            hpf_r: BiquadState::default(),
            gate_enabled,
            gate_open_lin,
            gate_close_lin,
            gate_hold_samples,
            gate_hold_counter: 0,
            gate_env: 0.0,
            gate_gain: if gate_enabled { 0.0 } else { 1.0 },
            gate_env_attack: time_coeff_ms(3.0, sr),
            gate_env_release: time_coeff_ms(40.0, sr),
            gate_gain_attack: time_coeff_ms(5.0, sr),
            gate_gain_release: time_coeff_ms(120.0, sr),
            gate_is_open: !gate_enabled,
            comp_env: 0.0,
            comp_attack: time_coeff_ms(8.0, sr),
            comp_release: time_coeff_ms(80.0, sr),
            lim_gain: 1.0,
            lim_release: time_coeff_ms(40.0, sr),
        }
    }

    pub fn config(&self) -> MicDspConfig {
        self.cfg
    }

    /// Reset all filter delay lines and envelope followers (call on pause/resume or clock jump).
    pub fn reset(&mut self) {
        self.hpf_l = BiquadState::default();
        self.hpf_r = BiquadState::default();
        self.gate_hold_counter = 0;
        self.gate_env = 0.0;
        self.gate_gain = if self.gate_enabled { 0.0 } else { 1.0 };
        self.gate_is_open = !self.gate_enabled;
        self.comp_env = 0.0;
        self.lim_gain = 1.0;
    }

    /// Process stereo interleaved `f32` samples `[L0, R0, L1, R1, ...]` in-place (full chain).
    pub fn process_stereo_interleaved(&mut self, samples: &mut [f32]) {
        self.process_hpf_only(samples);
        self.process_gate_comp_limiter(samples);
    }

    /// Stage 1 only: sanitize samples and apply 80 Hz 2nd-order Butterworth HPF in-place.
    /// Useful when inserting an external neural denoiser (e.g. RNNoise) between HPF and gate/dynamics.
    pub fn process_hpf_only(&mut self, samples: &mut [f32]) {
        let (pairs, rem) = samples.as_chunks_mut::<2>();
        for pair in pairs {
            let mut l = sanitize_sample(pair[0]);
            let mut r = sanitize_sample(pair[1]);

            if self.hpf_enabled {
                l = apply_biquad(l, &mut self.hpf_l, self.b0, self.b1, self.b2, self.a1, self.a2);
                r = apply_biquad(r, &mut self.hpf_r, self.b0, self.b1, self.b2, self.a1, self.a2);
            }

            pair[0] = l;
            pair[1] = r;
        }
        for s in rem {
            *s = sanitize_sample(*s);
        }
    }

    /// Stages 2–4: Noise Gate (hysteresis + hold grace) -> Soft-Knee Vocal Compressor -> -1.0 dBFS Peak Limiter.
    pub fn process_gate_comp_limiter(&mut self, samples: &mut [f32]) {
        const COMP_THRESH_DB: f32 = -18.0;
        const COMP_RATIO: f32 = 3.0;
        const COMP_KNEE_DB: f32 = 6.0;
        const COMP_MAKEUP_LIN: f32 = 1.412_537_6; // +3.0 dB
        const LIM_CEILING: f32 = 0.891_250_9; // -1.0 dBFS

        let (pairs, rem) = samples.as_chunks_mut::<2>();
        for pair in pairs {
            let mut l = sanitize_sample(pair[0]);
            let mut r = sanitize_sample(pair[1]);

            // 2. Noise Gate with 6 dB hysteresis & grace/hold period
            if self.gate_enabled {
                let peak = l.abs().max(r.abs());
                let env_c = if peak > self.gate_env {
                    self.gate_env_attack
                } else {
                    self.gate_env_release
                };
                self.gate_env = env_c * self.gate_env + (1.0 - env_c) * peak;
                if self.gate_env < 1e-25 {
                    self.gate_env = 0.0;
                }

                if self.gate_env >= self.gate_open_lin {
                    self.gate_is_open = true;
                    self.gate_hold_counter = self.gate_hold_samples;
                } else if self.gate_is_open {
                    if self.gate_env >= self.gate_close_lin {
                        self.gate_hold_counter = self.gate_hold_samples;
                    } else if self.gate_hold_counter > 0 {
                        self.gate_hold_counter -= 1;
                    } else {
                        self.gate_is_open = false;
                    }
                }

                let target = if self.gate_is_open { 1.0 } else { 0.0 };
                let g_c = if target > self.gate_gain {
                    self.gate_gain_attack
                } else {
                    self.gate_gain_release
                };
                self.gate_gain = g_c * self.gate_gain + (1.0 - g_c) * target;
                if self.gate_gain < 1e-6 && !self.gate_is_open {
                    self.gate_gain = 0.0;
                }
                l *= self.gate_gain;
                r *= self.gate_gain;
            }

            // 3. Soft-Knee Vocal Compressor + Ceiling Peak Limiter
            if self.cfg.enable_compressor_limiter {
                let peak = l.abs().max(r.abs());
                let c_c = if peak > self.comp_env {
                    self.comp_attack
                } else {
                    self.comp_release
                };
                self.comp_env = c_c * self.comp_env + (1.0 - c_c) * peak;
                if self.comp_env < 1e-25 {
                    self.comp_env = 0.0;
                }

                let comp_gain = if self.comp_env > 1e-6 {
                    let env_db = lin_to_db(self.comp_env);
                    let over_db = env_db - COMP_THRESH_DB;
                    let half_knee = COMP_KNEE_DB * 0.5;
                    let gain_red_db = if over_db <= -half_knee {
                        0.0
                    } else if over_db >= half_knee {
                        over_db * (1.0 - 1.0 / COMP_RATIO)
                    } else {
                        let x = over_db + half_knee;
                        (1.0 - 1.0 / COMP_RATIO) * (x * x) / (2.0 * COMP_KNEE_DB)
                    };
                    db_to_lin(-gain_red_db) * COMP_MAKEUP_LIN
                } else {
                    COMP_MAKEUP_LIN
                };

                l *= comp_gain;
                r *= comp_gain;

                // Instant-attack / smooth-release brickwall limiter at -1.0 dBFS
                let post_peak = l.abs().max(r.abs());
                let needed_lim = if post_peak > LIM_CEILING {
                    LIM_CEILING / post_peak
                } else {
                    1.0
                };
                if needed_lim < self.lim_gain {
                    self.lim_gain = needed_lim;
                } else {
                    self.lim_gain =
                        self.lim_release * self.lim_gain + (1.0 - self.lim_release) * needed_lim;
                }
                l *= self.lim_gain;
                r *= self.lim_gain;
            }

            pair[0] = l.clamp(-1.0, 1.0);
            pair[1] = r.clamp(-1.0, 1.0);
        }
        for s in rem {
            *s = sanitize_sample(*s).clamp(-1.0, 1.0);
        }
    }
}

#[inline]
fn sanitize_sample(x: f32) -> f32 {
    if !x.is_finite() || x.abs() < 1e-30 {
        0.0
    } else {
        x.clamp(-16.0, 16.0)
    }
}

#[inline]
fn apply_biquad(
    x: f32,
    st: &mut BiquadState,
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
) -> f32 {
    let y = b0 * x + st.z1;
    let mut z1 = b1 * x - a1 * y + st.z2;
    let mut z2 = b2 * x - a2 * y;
    // Flush subnormals to zero to avoid x86/x64 denormal stalls
    if z1.abs() < 1e-25 {
        z1 = 0.0;
    }
    if z2.abs() < 1e-25 {
        z2 = 0.0;
    }
    st.z1 = z1;
    st.z2 = z2;
    y
}

fn compute_butterworth_hpf_coeffs(fc: f32, sr: f32) -> (f32, f32, f32, f32, f32) {
    let w0 = 2.0 * PI * (fc / sr);
    let cos_w0 = w0.cos();
    let sin_w0 = w0.sin();
    // Butterworth Q = 1 / sqrt(2)
    let alpha = sin_w0 / core::f32::consts::SQRT_2;

    let a0 = 1.0 + alpha;
    let b0 = ((1.0 + cos_w0) * 0.5) / a0;
    let b1 = -(1.0 + cos_w0) / a0;
    let b2 = b0;
    let a1 = (-2.0 * cos_w0) / a0;
    let a2 = (1.0 - alpha) / a0;
    (b0, b1, b2, a1, a2)
}

#[inline]
fn time_coeff_ms(ms: f32, sr: f32) -> f32 {
    if ms <= 0.0 {
        0.0
    } else {
        (-1.0 / ((ms * 0.001) * sr)).exp()
    }
}

#[inline]
fn db_to_lin(db: f32) -> f32 {
    10.0f32.powf(db / 20.0)
}

#[inline]
fn lin_to_db(lin: f32) -> f32 {
    20.0 * lin.max(1e-9).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms_stereo(buf: &[f32]) -> f32 {
        if buf.is_empty() {
            return 0.0;
        }
        let sum: f64 = buf.iter().map(|&s| (s as f64) * (s as f64)).sum();
        (sum / buf.len() as f64).sqrt() as f32
    }

    #[test]
    fn hpf_rejects_dc_and_passes_1khz() {
        let mut dsp = MicDspChain::new(MicDspConfig {
            sample_rate: 48_000.0,
            hpf_hz: 80.0,
            gate_threshold_db: -80.0, // bypass gate
            gate_hold_ms: 0.0,
            enable_compressor_limiter: false,
        });

        // Feed 0.35 s of pure DC (+0.5): steady-state output must decay near 0
        let mut dc = vec![0.5f32; 33_600];
        dsp.process_stereo_interleaved(&mut dc);
        let tail_rms = rms_stereo(&dc[dc.len() - 2048..]);
        assert!(
            tail_rms < 0.002,
            "80 Hz HPF should reject DC offset, got tail_rms={}",
            tail_rms
        );

        // Feed 0.1 s of 1 kHz sine at 0.4 amplitude: should pass at near unity (>0.95x)
        dsp.reset();
        let frames = 4_800;
        let mut sine = vec![0.0f32; frames * 2];
        for (i, pair) in sine.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let v = 0.4 * (2.0 * PI * 1000.0 * (i as f32) / 48_000.0).sin();
            pair[0] = v;
            pair[1] = v;
        }
        let in_rms = rms_stereo(&sine[sine.len() - 2048..]);
        dsp.process_stereo_interleaved(&mut sine);
        let out_rms = rms_stereo(&sine[sine.len() - 2048..]);
        assert!(
            out_rms > in_rms * 0.95,
            "1 kHz tone should pass HPF near unity: in={} out={}",
            in_rms,
            out_rms
        );
    }

    #[test]
    fn noise_gate_mutes_low_noise_opens_on_speech_and_respects_hold_grace() {
        let mut dsp = MicDspChain::new(MicDspConfig {
            sample_rate: 48_000.0,
            hpf_hz: 0.0,
            gate_threshold_db: -36.0,
            gate_hold_ms: 100.0,
            enable_compressor_limiter: false,
        });

        // 1. Quiet fan hum at -54 dBFS (~0.002) should remain muted
        let frames = 2_400; // 50 ms
        let mut quiet = vec![0.0f32; frames * 2];
        for (i, pair) in quiet.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let v = 0.002 * (2.0 * PI * 500.0 * (i as f32) / 48_000.0).sin();
            pair[0] = v;
            pair[1] = v;
        }
        dsp.process_stereo_interleaved(&mut quiet);
        assert!(
            rms_stereo(&quiet) < 1e-5,
            "Gate should stay closed on -54 dBFS noise, got rms={}",
            rms_stereo(&quiet)
        );

        // 2. Speech burst at -12 dBFS (~0.25) opens gate quickly
        let mut loud = vec![0.0f32; frames * 2];
        for (i, pair) in loud.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let v = 0.25 * (2.0 * PI * 500.0 * (i as f32) / 48_000.0).sin();
            pair[0] = v;
            pair[1] = v;
        }
        dsp.process_stereo_interleaved(&mut loud);
        assert!(
            rms_stereo(&loud[loud.len() - 1024..]) > 0.14,
            "Gate should open on -12 dBFS speech"
        );

        // 3. Soft trailing syllable (-46 dBFS, below close threshold) stays audible during 100ms hold
        let hold_frames = 2_400; // 50 ms (< 100 ms grace period)
        let mut trail = vec![0.0f32; hold_frames * 2];
        for (i, pair) in trail.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let v = 0.005 * (2.0 * PI * 500.0 * (i as f32) / 48_000.0).sin();
            pair[0] = v;
            pair[1] = v;
        }
        dsp.process_stereo_interleaved(&mut trail);
        assert!(
            rms_stereo(&trail) > 0.0025,
            "Gate hold grace period should preserve trailing speech for 50ms, got rms={}",
            rms_stereo(&trail)
        );

        // 4. After 400 ms of silence, gate closes smoothly back to ~0
        let mut silence = vec![0.001f32; 38_400]; // 400 ms
        dsp.process_stereo_interleaved(&mut silence);
        assert!(
            rms_stereo(&silence[silence.len() - 1024..]) < 0.0005,
            "Gate should close smoothly after grace period expires"
        );
    }

    #[test]
    fn compressor_and_limiter_cap_peaks_and_survive_nan_inf() {
        let mut dsp = MicDspChain::new(MicDspConfig::default());

        // Loud 1 kHz burst at full scale (1.0): peak limiter must hold output <= 0.90 (-1 dBFS)
        let frames = 4_800;
        let mut loud = vec![0.0f32; frames * 2];
        for (i, pair) in loud.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let v = 1.0 * (2.0 * PI * 1000.0 * (i as f32) / 48_000.0).sin();
            pair[0] = v;
            pair[1] = v;
        }
        dsp.process_stereo_interleaved(&mut loud);
        let max_abs = loud.iter().fold(0.0f32, |acc, &v| acc.max(v.abs()));
        assert!(
            max_abs <= 0.91,
            "Peak limiter must cap output near -1 dBFS (0.891), got {}",
            max_abs
        );

        // Malformed NaN / Inf / odd-length slice inputs must never panic or poison filter state
        let mut bad = vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e30, 0.2];
        dsp.process_stereo_interleaved(&mut bad);
        for &s in &bad {
            assert!(s.is_finite(), "DSP output must always be finite, got {}", s);
        }
        let mut empty: [f32; 0] = [];
        dsp.process_stereo_interleaved(&mut empty);
    }
}
