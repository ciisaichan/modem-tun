//! ITU-T, Bell, `V.X1-HS`, and `V.X2-HS` acoustic handshake signal generators (48 kHz mono PCM).

use std::f32::consts::TAU;
use std::f64::consts::TAU as TAU64;

use crate::config::{ModemPreset, NodeRole, Vx1Tier, Vx2Profile};
use crate::dsp::framing::FLAG_CTRL;
use crate::dsp::modem::build_tx_rx_modems_for_session;
use crate::dsp::SAMPLE_RATE;

use super::{
    V34_ACTIVE_HARMONICS, VX1_ALL_ACTIVE_COUNT, VX1_LOW_ACTIVE, VX1_MID_ACTIVE, VX1_ULTRA_ACTIVE,
    VX1_UPPER_ACTIVE,
};

// ============================================================================
// ITU-T & Bell Signal Generators (48 kHz Mono PCM)
// ============================================================================

/// Standard ITU-T Q.23 DTMF `(row_hz, col_hz)` tone pairs.
fn dtmf_freqs(digit: char) -> Option<(f32, f32)> {
    match digit {
        '1' => Some((697.0, 1209.0)),
        '2' => Some((697.0, 1336.0)),
        '3' => Some((697.0, 1477.0)),
        '4' => Some((770.0, 1209.0)),
        '5' => Some((770.0, 1336.0)),
        '6' => Some((770.0, 1477.0)),
        '7' => Some((852.0, 1209.0)),
        '8' => Some((852.0, 1336.0)),
        '9' => Some((852.0, 1477.0)),
        '*' => Some((941.0, 1209.0)),
        '0' => Some((941.0, 1336.0)),
        '#' => Some((941.0, 1477.0)),
        _ => None,
    }
}

#[allow(dead_code)]
pub fn gen_dial_tone_and_dtmf(number: &str) -> Vec<f32> {
    gen_dial_tone_and_dtmf_with_duration(number, 68)
}

/// Generate ITU-T Q.23 dial tone (`350 + 440 Hz`) followed by DTMF digits with configurable
/// tone duration `dtmf_ms` (Hayes `S11` register, `40..=200 ms`).
pub fn gen_dial_tone_and_dtmf_with_duration(number: &str, dtmf_ms: u32) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let tone_secs = (dtmf_ms.clamp(40, 200) as f32) / 1000.0;
    let gap_secs = (tone_secs * 0.52).clamp(0.028, 0.080);
    let mut out = Vec::with_capacity(SAMPLE_RATE as usize * 2);
    append_dual_tone(&mut out, 350.0, 440.0, 0.28, 0.42, sr);
    append_silence(&mut out, 0.06, sr);
    for ch in number.chars() {
        if let Some((f1, f2)) = dtmf_freqs(ch) {
            append_dual_tone(&mut out, f1, f2, tone_secs, 0.46, sr);
            append_silence(&mut out, gap_secs, sr);
        }
    }
    append_silence(&mut out, 0.10, sr);
    out
}

pub fn gen_ringback() -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let mut out = Vec::new();
    append_dual_tone(&mut out, 440.0, 480.0, 0.42, 0.38, sr);
    append_silence(&mut out, 0.12, sr);
    out
}

pub fn gen_single_tone(freq_hz: f32, secs: f32, amp: f32) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let count = (secs * sr) as usize;
    let ramp = (0.004 * sr) as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let env = edge_envelope(i, count, ramp);
        out.push((TAU * freq_hz * i as f32 / sr).sin() * amp * env);
    }
    out
}

pub fn gen_dual_tone(f1: f32, f2: f32, secs: f32, amp: f32) -> Vec<f32> {
    let mut out = Vec::new();
    append_dual_tone(&mut out, f1, f2, secs, amp, SAMPLE_RATE as f32);
    out
}

/// ITU-T V.25 / V.8 `ANSam`: `2100 Hz` carrier optionally AM-modulated at `15 Hz` (20% depth)
/// with exact `180°` phase reversals every `450 ms` to disable PSTN echo cancellers.
pub fn gen_ansam(secs: f32, enable_am_15hz: bool, enable_phase_flips: bool) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let count = (secs * sr) as usize;
    let flip_interval = (0.450 * sr) as usize;
    let ramp = (0.005 * sr) as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let sign = if enable_phase_flips && !(i / flip_interval).is_multiple_of(2) {
            -1.0
        } else {
            1.0
        };
        let am = if enable_am_15hz {
            1.0 + 0.20 * (TAU * 15.0 * i as f32 / sr).sin()
        } else {
            1.0
        };
        let env = edge_envelope(i, count, ramp);
        out.push((TAU * 2100.0 * i as f32 / sr).sin() * 0.42 * sign * am * env);
    }
    out
}

/// ITU-T V.22bis `USB1` (Answerer high-band 2400 Hz unscrambled 1s at 600 Bd -> 2250/2550 Hz
/// spectral pair + `-6 dB` 1800 Hz guard tone).
pub fn gen_v22bis_usb1(secs: f32) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let count = (secs * sr) as usize;
    let ramp = (0.005 * sr) as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let t = i as f32 / sr;
        // 600 Bd +270° (-90°) per symbol shift yields carrier at 2400 - 150 = 2250 Hz + 2400 Hz tone + 1800 Hz guard.
        let s = (TAU * 2400.0 * t).sin() * 0.28
            + (TAU * 2250.0 * t).sin() * 0.14
            + (TAU * 1800.0 * t).sin() * 0.22;
        out.push(s * edge_envelope(i, count, ramp));
    }
    out
}

/// ITU-T V.22bis `S1` signal (100–140 ms double-dibit `00`/`11` alternating ±90° phase pattern).
pub fn gen_v22bis_s1(secs: f32, high_band: bool) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let fc = if high_band { 2400.0 } else { 1200.0 };
    let count = (secs * sr) as usize;
    let sps = (SAMPLE_RATE / 600) as usize;
    let ramp = (0.004 * sr) as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let sym = i / sps;
        let phase_off = if sym.is_multiple_of(2) {
            0.0
        } else {
            std::f32::consts::FRAC_PI_2
        };
        let env = edge_envelope(i, count, ramp);
        out.push((TAU * fc * i as f32 / sr + phase_off).sin() * 0.44 * env);
    }
    out
}

/// ITU-T V.34 Line Probing `L1` (+4 dB boost) + `L2` (nominal power) 21-tone 150 Hz comb
/// (`150..3750 Hz`, omitting `900, 1200, 1800, 2400 Hz`) — the iconic dial-up "BONG" chord!
pub fn gen_v34_l1_l2_comb(l1_secs: f32, l2_secs: f32) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let n_l1 = (l1_secs * sr) as usize;
    let n_l2 = (l2_secs * sr) as usize;
    let total = n_l1 + n_l2;
    let ramp = (0.004 * sr) as usize;

    // Schroder low-crest-factor phase table across the 21 active comb tones.
    let phases: Vec<f32> = (0..V34_ACTIVE_HARMONICS.len())
        .map(|idx| std::f32::consts::PI * (idx as f32) * (idx as f32) / 21.0)
        .collect();

    let mut raw = Vec::with_capacity(total);
    let mut peak = 1e-6f32;
    for i in 0..total {
        let t = i as f32 / sr;
        let mut acc = 0.0f32;
        for (&h, &ph) in V34_ACTIVE_HARMONICS.iter().zip(phases.iter()) {
            let f = (h as f32) * 150.0;
            acc += (TAU * f * t + ph).cos();
        }
        peak = peak.max(acc.abs());
        raw.push(acc);
    }

    let inv_peak = 1.0 / peak;
    for (i, sample) in raw.iter_mut().enumerate() {
        // L1 is transmitted ~4 dB hotter than L2 (mirroring ITU-T V.34 Section 11.2).
        let level = if i < n_l1 { 0.68 } else { 0.44 };
        let env = edge_envelope(i, total, ramp);
        *sample = (*sample * inv_peak) * level * env;
    }
    raw
}

/// `V.X1-HS v1.0` ascending 3-tone wideband wakeup triad (`1150 -> 2650 -> 5150 Hz`).
pub fn gen_vx1_wake() -> Vec<f32> {
    let mut out = Vec::new();
    for &f in &[1150.0f32, 2650.0, 5150.0] {
        out.extend_from_slice(&gen_single_tone(f, 0.048, 0.42));
    }
    append_silence(&mut out, 0.03, SAMPLE_RATE as f32);
    out
}

/// `V.X1-HS v1.0` dual-harmonic Answer Beacon (`2100 + 6300 Hz` with 25 Hz shimmer).
pub fn gen_vx1_answer_beacon(secs: f32) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let count = (secs * sr) as usize;
    let ramp = (0.005 * sr) as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let t = i as f32 / sr;
        let am = 1.0 + 0.15 * (TAU * 25.0 * t).sin();
        let s = ((TAU * 2100.0 * t).sin() + (TAU * 6300.0 * t).sin()) * 0.24 * am;
        out.push(s * edge_envelope(i, count, ramp));
    }
    out
}

/// `V.X1-HS v1.0` linear wideband sonar chirp sweep (`300 Hz -> 20,000 Hz`).
pub fn gen_vx1_chirp(secs: f32) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let count = (secs * sr) as usize;
    let ramp = (0.006 * sr) as usize;
    let f0 = 300.0f64;
    let f1 = 20_000.0f64;
    let dur = secs as f64;
    let k = (f1 - f0) / dur.max(1e-3);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let t = i as f64 / SAMPLE_RATE as f64;
        let phase = TAU64 * (f0 * t + 0.5 * k * t * t);
        let env = edge_envelope(i, count, ramp);
        out.push((phase.sin() as f32) * 0.44 * env);
    }
    out
}

/// `V.X1-HS v1.0` 31-tone + 8-notch Schroeder-phase wideband comb (`500..19,500 Hz`, 500 Hz grid).
pub fn gen_vx1_wideband_comb(secs: f32) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let total = (secs * sr) as usize;
    let ramp = (0.005 * sr) as usize;

    let mut active = Vec::with_capacity(VX1_ALL_ACTIVE_COUNT);
    active.extend_from_slice(&VX1_LOW_ACTIVE);
    active.extend_from_slice(&VX1_MID_ACTIVE);
    active.extend_from_slice(&VX1_UPPER_ACTIVE);
    active.extend_from_slice(&VX1_ULTRA_ACTIVE);

    let phases: Vec<f32> = (0..active.len())
        .map(|idx| std::f32::consts::PI * (idx as f32) * (idx as f32) / active.len() as f32)
        .collect();

    let mut raw = Vec::with_capacity(total);
    let mut peak = 1e-6f32;
    for i in 0..total {
        let t = i as f32 / sr;
        let mut acc = 0.0f32;
        for (&h, &ph) in active.iter().zip(phases.iter()) {
            let f = (h as f32) * 500.0;
            acc += (TAU * f * t + ph).cos();
        }
        peak = peak.max(acc.abs());
        raw.push(acc);
    }

    // Target RMS ~0.26 / peak <= 0.62 (matching V.X2 sounder headroom so real analog inputs never clip).
    let rms = (raw.iter().map(|s| s * s).sum::<f32>() / raw.len().max(1) as f32)
        .sqrt()
        .max(1e-6);
    let gain = (0.26 / rms).min(0.62 / peak);
    for (i, sample) in raw.iter_mut().enumerate() {
        let env = edge_envelope(i, total, ramp);
        *sample = (*sample * gain) * env;
    }
    raw
}

/// `V.X2-HS v2.0` ascending 4-note wideband harmonic wakeup (`1.2 -> 2.8 -> 6.0 -> 12.0 kHz`).
pub fn gen_vx2_wake() -> Vec<f32> {
    let mut out = Vec::new();
    for &f in &[1200.0f32, 2800.0, 6000.0, 12000.0] {
        out.extend_from_slice(&gen_single_tone(f, 0.042, 0.40));
    }
    append_silence(&mut out, 0.03, SAMPLE_RATE as f32);
    out
}

/// `V.X2-HS v2.0` dual-harmonic Answer Beacon (`2100 + 8400 Hz` with 25 Hz shimmer).
pub fn gen_vx2_answer_beacon(secs: f32) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let count = (secs * sr) as usize;
    let ramp = (0.005 * sr) as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let t = i as f32 / sr;
        let am = 1.0 + 0.15 * (TAU * 25.0 * t).sin();
        let s = ((TAU * 2100.0 * t).sin() + (TAU * 8400.0 * t).sin()) * 0.24 * am;
        out.push(s * edge_envelope(i, count, ramp));
    }
    out
}

/// Generate a short broadband equalizer training burst (`TRN` / `SB1` / `B1` / `X-TRN`) using the
/// actual negotiated standard's modulator so the FFT & spectrum show authentic training.
pub fn gen_broadband_trn(preset: ModemPreset, role: NodeRole) -> Vec<f32> {
    gen_broadband_trn_for_session(preset, role, None, None)
}

pub fn gen_broadband_trn_for_session(
    preset: ModemPreset,
    role: NodeRole,
    vx1_tier: Option<Vx1Tier>,
    vx2_profile: Option<Vx2Profile>,
) -> Vec<f32> {
    let (mut tx, _rx) = build_tx_rx_modems_for_session(preset, role, vx1_tier, vx2_profile);
    let bps = if preset == ModemPreset::Vx2HyperOfdm {
        vx2_profile
            .unwrap_or_else(Vx2Profile::turbo_48k_1024qam)
            .net_bitrate_bps()
    } else if preset == ModemPreset::Vx1HyperBand {
        vx1_tier.unwrap_or(Vx1Tier::T4Turbo80k).bitrate_bps()
    } else {
        preset.bitrate_bps()
    };
    let len = match bps {
        0..=300 => 10,
        301..=1200 => 36,
        1201..=2400 => 72,
        2401..=4800 => 140,
        4801..=16_000 => 280,
        16_001..=32_000 => 640,
        _ => 1200,
    };
    let training_ones = vec![0xFFu8; len];
    tx.modulate_frame(FLAG_CTRL, &training_ones)
}

pub(super) fn append_dual_tone(out: &mut Vec<f32>, f1: f32, f2: f32, secs: f32, amp: f32, sr: f32) {
    let count = (secs * sr) as usize;
    let ramp = (0.004 * sr) as usize;
    for i in 0..count {
        let env = edge_envelope(i, count, ramp);
        let s =
            ((TAU * f1 * i as f32 / sr).sin() + (TAU * f2 * i as f32 / sr).sin()) * 0.5 * amp * env;
        out.push(s);
    }
}

pub(super) fn append_silence(out: &mut Vec<f32>, secs: f32, sr: f32) {
    out.extend(std::iter::repeat_n(0.0f32, (secs * sr) as usize));
}

#[inline]
fn edge_envelope(idx: usize, total: usize, ramp: usize) -> f32 {
    if ramp == 0 || total == 0 {
        return 1.0;
    }
    let r = ramp.min(total / 2);
    if idx < r {
        idx as f32 / r as f32
    } else if idx >= total - r {
        (total - 1 - idx) as f32 / r as f32
    } else {
        1.0
    }
}
