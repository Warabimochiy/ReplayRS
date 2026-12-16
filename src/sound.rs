use std::f32::consts::PI;
use std::sync::{Mutex, OnceLock};
use windows::core::PCWSTR;
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT, SND_SYNC};

const SR: u32 = 48_000;

static BASE_OK_PCM: OnceLock<Vec<f32>> = OnceLock::new();
static BASE_START_PCM: OnceLock<Vec<f32>> = OnceLock::new();
static BASE_ERR_PCM: OnceLock<Vec<f32>> = OnceLock::new();
static ACTIVE_WAV: Mutex<Vec<u8>> = Mutex::new(Vec::new());

/// Play Velvet Double Tap (#6) confirmation chime scaled by `volume` (0.0..=2.0).
pub fn play_save_chime(volume: f32) {
    let vol = volume.clamp(0.0, 2.0);
    if vol <= 0.001 {
        return;
    }
    let base = BASE_OK_PCM.get_or_init(synth_velvet_double_tap);
    play_scaled_pcm(base, vol);
}

/// Play single soft Velvet tap when manual recording begins.
pub fn play_rec_start_chime(volume: f32) {
    let vol = volume.clamp(0.0, 2.0);
    if vol <= 0.001 {
        return;
    }
    let base = BASE_START_PCM.get_or_init(synth_velvet_single_start);
    play_scaled_pcm(base, vol);
}

/// Play subtle downward tone on error scaled by `volume` (0.0..=2.0).
pub fn play_error_chime(volume: f32) {
    let vol = volume.clamp(0.0, 2.0);
    if vol <= 0.001 {
        return;
    }
    let base = BASE_ERR_PCM.get_or_init(synth_error_tone);
    play_scaled_pcm(base, vol);
}

fn play_scaled_pcm(base_stereo: &[f32], volume: f32) {
    let Ok(mut wav_guard) = ACTIVE_WAV.lock() else {
        return;
    };
    unsafe {
        // Synchronously stop any active in-memory playback before mutating ACTIVE_WAV
        let _ = PlaySoundW(PCWSTR::null(), None, SND_SYNC);
    }

    encode_scaled_wav(base_stereo, volume, &mut wav_guard);

    unsafe {
        let _ = PlaySoundW(
            PCWSTR(wav_guard.as_ptr() as *const u16),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

fn smooth_attack(dt: f64, attack_sec: f64) -> f64 {
    let a = (dt / attack_sec).clamp(0.0, 1.0);
    0.5 - 0.5 * (a * std::f64::consts::PI).cos()
}

/// Sample #6: Velvet Double Tap — warm, subtle low-mid double tap (zero high-freq distraction)
fn synth_velvet_double_tap() -> Vec<f32> {
    let n = (SR as f64 * 0.24) as usize;
    let mut stereo = vec![0.0f32; n * 2];

    // (start_sec, base_freq_hz, amp, decay, pan)
    let taps: &[(f64, f64, f64, f64, f64)] = &[
        (0.000, 310.0, 0.34, 34.0, -0.10),
        (0.062, 465.0, 0.34, 28.0, 0.10),
    ];

    for i in 0..n {
        let t = i as f64 / SR as f64;
        let mut sl = 0.0f64;
        let mut sr = 0.0f64;

        for &(start, f, amp, dec, pan) in taps {
            if t >= start {
                let dt = t - start;
                let env = smooth_attack(dt, 0.002) * (-dt * dec).exp();
                let pitch_drop = f + 120.0 * (-dt * 120.0).exp();
                let s = (2.0 * std::f64::consts::PI * pitch_drop * dt).sin();
                let v = s * env * amp;
                sl += v * (1.0 - pan);
                sr += v * (1.0 + pan);
            }
        }

        let tail = ((n - 1 - i) as f64 / 180.0).min(1.0);
        stereo[i * 2] = (sl * tail) as f32;
        stereo[i * 2 + 1] = (sr * tail) as f32;
    }

    stereo
}

fn synth_velvet_single_start() -> Vec<f32> {
    let n = (SR as f64 * 0.15) as usize;
    let mut stereo = vec![0.0f32; n * 2];
    for i in 0..n {
        let t = i as f64 / SR as f64;
        let env = smooth_attack(t, 0.002) * (-t * 32.0).exp();
        let pitch = 380.0 + 100.0 * (-t * 110.0).exp();
        let v = (2.0 * std::f64::consts::PI * pitch * t).sin() * env * 0.34;
        let tail = ((n - 1 - i) as f64 / 160.0).min(1.0);
        let s = (v * tail) as f32;
        stereo[i * 2] = s;
        stereo[i * 2 + 1] = s;
    }
    stereo
}

fn synth_error_tone() -> Vec<f32> {
    let n = (SR as f32 * 0.28) as usize;
    let mut stereo = vec![0.0f32; n * 2];

    let notes: &[(f32, f32, f32, f32)] = &[
        (0.000, 380.0, 0.24, 20.0),
        (0.085, 270.0, 0.26, 18.0),
    ];

    for i in 0..n {
        let t = i as f32 / SR as f32;
        let mut sig = 0.0f32;
        for &(start, freq, amp, decay) in notes {
            if t >= start {
                let dt = t - start;
                let attack = (dt / 0.004).clamp(0.0, 1.0);
                let env = attack * (-dt * decay).exp();
                sig += (2.0 * PI * freq * dt).sin() * env * amp;
            }
        }
        let tail = ((n - 1 - i) as f32 / 180.0).min(1.0);
        let v = sig * tail;
        stereo[i * 2] = v;
        stereo[i * 2 + 1] = v;
    }

    stereo
}

fn encode_scaled_wav(base_stereo: &[f32], volume: f32, wav: &mut Vec<u8>) {
    let channels: u16 = 2;
    let data_bytes = (base_stereo.len() * 2) as u32;
    let byte_rate = SR * (channels as u32) * 2;
    let block_align = channels * 2;

    wav.clear();
    wav.reserve(44 + data_bytes as usize);

    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&SR.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());

    for &sample in base_stereo {
        let scaled = (sample * volume).clamp(-0.96, 0.96);
        let s16 = (scaled * i16::MAX as f32) as i16;
        wav.extend_from_slice(&s16.to_le_bytes());
    }
}
