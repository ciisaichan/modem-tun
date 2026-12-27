//! ITU-T, Bell, `V.X1-HS`, and `V.X2-HS` acoustic handshake signal generators (48 kHz mono PCM).

use std::f32::consts::TAU;
use std::f64::consts::TAU as TAU64;

use crate::config::{ModemPreset, NodeRole, RegionCode, Vx1Tier, Vx2Profile};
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

/// Regional dialing & telephony options for Caller handshake synthesis (`AT+GCI`, `ATDP`, `ATS8`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DialOptions {
    pub region: RegionCode,
    pub pulse_dial: bool,
    pub s8_pause_secs: u8,
}

impl Default for DialOptions {
    fn default() -> Self {
        Self {
            region: RegionCode::Usa,
            pulse_dial: false,
            s8_pause_secs: 2,
        }
    }
}

/// Standard ITU-T Q.23 DTMF `(row_hz, col_hz)` tone pairs including extended `A`–`D` (1633 Hz).
fn dtmf_freqs(digit: char) -> Option<(f32, f32)> {
    match digit {
        '1' => Some((697.0, 1209.0)),
        '2' => Some((697.0, 1336.0)),
        '3' => Some((697.0, 1477.0)),
        'A' | 'a' => Some((697.0, 1633.0)),
        '4' => Some((770.0, 1209.0)),
        '5' => Some((770.0, 1336.0)),
        '6' => Some((770.0, 1477.0)),
        'B' | 'b' => Some((770.0, 1633.0)),
        '7' => Some((852.0, 1209.0)),
        '8' => Some((852.0, 1336.0)),
        '9' => Some((852.0, 1477.0)),
        'C' | 'c' => Some((852.0, 1633.0)),
        '*' => Some((941.0, 1209.0)),
        '0' => Some((941.0, 1336.0)),
        '#' => Some((941.0, 1477.0)),
        'D' | 'd' => Some((941.0, 1633.0)),
        _ => None,
    }
}

/// Synthesize a standard North American (`350 + 440 Hz`) dial tone.
#[allow(dead_code)]
pub fn gen_dial_tone(duration_sec: f32, amp: f32) -> Vec<f32> {
    gen_dial_tone_for_region(RegionCode::Usa, duration_sec, amp)
}

/// Synthesize a regional PSTN dial tone per ITU-T E.180 / national standards:
/// - USA (`B5`): `350 + 440 Hz`
/// - China (`26`): `450 Hz`
/// - Europe (`FD`): `425 Hz`
/// - UK (`B4`): `350 + 440 Hz`
/// - Japan (`00`): `400 Hz`
pub fn gen_dial_tone_for_region(region: RegionCode, duration_sec: f32, amp: f32) -> Vec<f32> {
    let dur = duration_sec.max(0.0);
    match region {
        RegionCode::Usa | RegionCode::Uk => gen_dual_tone(350.0, 440.0, dur, amp),
        RegionCode::China => gen_single_tone(450.0, dur, amp),
        RegionCode::Europe => gen_single_tone(425.0, dur, amp),
        RegionCode::Japan => gen_single_tone(400.0, dur, amp),
    }
}

/// Synthesize a regional PSTN ringback tone per ITU-T E.180 / national standards:
/// - USA (`B5`): `440 + 480 Hz`
/// - China (`26`): `450 Hz`
/// - Europe (`FD`): `425 Hz`
/// - UK (`B4`): `400 + 450 Hz`
/// - Japan (`00`): `400 Hz` with `16 Hz` amplitude modulation
pub fn gen_ringback_for_region(region: RegionCode, duration_sec: f32, amp: f32) -> Vec<f32> {
    let dur = duration_sec.max(0.0);
    match region {
        RegionCode::Usa => gen_dual_tone(440.0, 480.0, dur, amp),
        RegionCode::China => gen_single_tone(450.0, dur, amp),
        RegionCode::Europe => gen_single_tone(425.0, dur, amp),
        RegionCode::Uk => gen_dual_tone(400.0, 450.0, dur, amp),
        RegionCode::Japan => {
            let sr = SAMPLE_RATE as f32;
            let count = (dur * sr) as usize;
            let ramp = (0.004 * sr) as usize;
            let mut out = Vec::with_capacity(count);
            for i in 0..count {
                let t = i as f32 / sr;
                let am = 0.78 + 0.22 * (TAU * 16.0 * t).sin();
                let env = edge_envelope(i, count, ramp);
                out.push((TAU * 400.0 * t).sin() * amp * am * env);
            }
            out
        }
    }
}

/// Synthesize ITU-T Q.23 DTMF digits (`0-9`, `*`, `#`, `A-D`) with `,` comma-pause modifier (`S8`).
pub fn gen_dtmf_string_with_modifiers(
    digits: &str,
    tone_ms: u32,
    gap_ms: u32,
    pause_secs: u8,
    amp: f32,
) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let tone_secs = (tone_ms.clamp(40, 200) as f32) / 1000.0;
    let gap_secs = (gap_ms.clamp(20, 200) as f32) / 1000.0;
    let pause_dur = pause_secs.min(60) as f32;
    let mut out = Vec::new();
    for ch in digits.chars() {
        if ch == ',' {
            append_silence(&mut out, pause_dur, sr);
        } else if let Some((f1, f2)) = dtmf_freqs(ch) {
            append_dual_tone(&mut out, f1, f2, tone_secs, amp, sr);
            append_silence(&mut out, gap_secs, sr);
        }
    }
    out
}

/// Synthesize ITU-T Q.23 DTMF digits (`0-9`, `*`, `#`, `A-D`) using the default 2-second `,` pause.
#[allow(dead_code)]
pub fn gen_dtmf_string(digits: &str, tone_ms: u32, gap_ms: u32, amp: f32) -> Vec<f32> {
    gen_dtmf_string_with_modifiers(digits, tone_ms, gap_ms, 2, amp)
}

/// Synthesize authentic 10 PPS rotary pulse-dialing (`ATDP`) click-train audio:
/// - Each pulse is `100 ms` (`60 ms` break + `40 ms` make, 60/40 break-make ratio) with damped
///   mechanical relay open/close transients.
/// - Digits `'1'..='9'` emit `1..=9` pulses; `'0'` emits `10` pulses.
/// - Inter-digit pause is `150 ms`; `,` inserts `pause_secs` seconds of silence (`S8`).
pub fn gen_pulse_dial_string(digits: &str, pause_secs: u8, amp: f32) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let break_samples = (0.060 * sr) as usize; // 2880 samples (60 ms)
    let make_samples = (0.040 * sr) as usize; // 1920 samples (40 ms)
    let inter_digit_secs = 0.150f32;
    let pause_dur = pause_secs.min(60) as f32;
    let gain = amp.clamp(0.0, 1.0);
    let mut out = Vec::new();

    for ch in digits.chars() {
        if ch == ',' {
            append_silence(&mut out, pause_dur, sr);
            continue;
        }
        let pulses = match ch {
            '1'..='9' => (ch as u8 - b'0') as usize,
            '0' => 10usize,
            _ => continue,
        };
        for _ in 0..pulses {
            // 60 ms loop-break phase: sharp relay-opening click transient followed by open-line silence.
            for i in 0..break_samples {
                let t = i as f32 / sr;
                let s = if t < 0.012 {
                    let decay = (-t / 0.0014).exp();
                    let click =
                        0.65 * (TAU * 1350.0 * t).sin() + 0.35 * (TAU * 2700.0 * t).sin();
                    (click * decay * gain).clamp(-gain, gain)
                } else {
                    0.0
                };
                out.push(s);
            }
            // 40 ms loop-make phase: softer relay-closing click followed by quiet closed-line hold.
            for i in 0..make_samples {
                let t = i as f32 / sr;
                let s = if t < 0.010 {
                    let decay = (-t / 0.0011).exp();
                    let click =
                        0.60 * (TAU * 950.0 * t).sin() + 0.40 * (TAU * 2100.0 * t).sin();
                    (click * decay * 0.72 * gain).clamp(-gain, gain)
                } else {
                    0.0
                };
                out.push(s);
            }
        }
        append_silence(&mut out, inter_digit_secs, sr);
    }
    out
}

/// Generate a complete regional dial tone + dialing audio sequence (`ATDT` DTMF or `ATDP` pulse).
pub fn gen_dial_sequence(number: &str, dtmf_ms: u32, opts: DialOptions) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let mut out = Vec::with_capacity(SAMPLE_RATE as usize * 2);
    out.extend_from_slice(&gen_dial_tone_for_region(opts.region, 0.28, 0.42));
    append_silence(&mut out, 0.06, sr);
    if opts.pulse_dial {
        out.extend_from_slice(&gen_pulse_dial_string(number, opts.s8_pause_secs, 0.55));
    } else {
        let tone_ms = dtmf_ms.clamp(40, 200);
        let gap_ms = ((tone_ms as f32) * 0.52).round().clamp(28.0, 80.0) as u32;
        out.extend_from_slice(&gen_dtmf_string_with_modifiers(
            number,
            tone_ms,
            gap_ms,
            opts.s8_pause_secs,
            0.46,
        ));
    }
    append_silence(&mut out, 0.10, sr);
    out
}

#[allow(dead_code)]
pub fn gen_dial_tone_and_dtmf(number: &str) -> Vec<f32> {
    gen_dial_tone_and_dtmf_with_duration(number, 68)
}

/// Generate ITU-T Q.23 dial tone (`350 + 440 Hz`) followed by DTMF digits with configurable
/// tone duration `dtmf_ms` (Hayes `S11` register, `40..=200 ms`).
pub fn gen_dial_tone_and_dtmf_with_duration(number: &str, dtmf_ms: u32) -> Vec<f32> {
    gen_dial_sequence(number, dtmf_ms, DialOptions::default())
}

pub fn gen_ringback() -> Vec<f32> {
    let mut out = gen_ringback_for_region(RegionCode::Usa, 0.42, 0.38);
    append_silence(&mut out, 0.12, SAMPLE_RATE as f32);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::handshake::detectors::{block_matches_dual_tone, block_matches_single_tone};

    #[test]
    fn regional_dial_tones_and_ringback_match_itu_frequencies() {
        let mid = 4800..4800 + 2400;

        // Dial tones: USA/UK 350+440 Hz, China 450 Hz, Europe 425 Hz, Japan 400 Hz.
        let default_dt = gen_dial_tone(0.30, 0.42);
        assert!(block_matches_dual_tone(&default_dt[mid.clone()], 350.0, 440.0, 0.35));

        let usa_dt = gen_dial_tone_for_region(RegionCode::Usa, 0.30, 0.42);
        assert!(block_matches_dual_tone(&usa_dt[mid.clone()], 350.0, 440.0, 0.35));

        let uk_dt = gen_dial_tone_for_region(RegionCode::Uk, 0.30, 0.42);
        assert!(block_matches_dual_tone(&uk_dt[mid.clone()], 350.0, 440.0, 0.35));

        let cn_dt = gen_dial_tone_for_region(RegionCode::China, 0.30, 0.42);
        assert!(block_matches_single_tone(&cn_dt[mid.clone()], 450.0, 0.85));
        assert!(!block_matches_single_tone(&cn_dt[mid.clone()], 350.0, 0.25));

        let eu_dt = gen_dial_tone_for_region(RegionCode::Europe, 0.30, 0.42);
        assert!(block_matches_single_tone(&eu_dt[mid.clone()], 425.0, 0.85));

        let jp_dt = gen_dial_tone_for_region(RegionCode::Japan, 0.30, 0.42);
        assert!(block_matches_single_tone(&jp_dt[mid.clone()], 400.0, 0.85));

        // Ringback tones: USA 440+480 Hz, China 450 Hz, Europe 425 Hz, UK 400+450 Hz, Japan 400 Hz AM.
        let usa_rb = gen_ringback_for_region(RegionCode::Usa, 0.30, 0.40);
        assert!(block_matches_dual_tone(&usa_rb[mid.clone()], 440.0, 480.0, 0.35));

        let cn_rb = gen_ringback_for_region(RegionCode::China, 0.30, 0.40);
        assert!(block_matches_single_tone(&cn_rb[mid.clone()], 450.0, 0.85));

        let eu_rb = gen_ringback_for_region(RegionCode::Europe, 0.30, 0.40);
        assert!(block_matches_single_tone(&eu_rb[mid.clone()], 425.0, 0.85));

        let uk_rb = gen_ringback_for_region(RegionCode::Uk, 0.30, 0.40);
        assert!(block_matches_dual_tone(&uk_rb[mid.clone()], 400.0, 450.0, 0.35));

        let jp_rb = gen_ringback_for_region(RegionCode::Japan, 0.30, 0.40);
        assert!(block_matches_single_tone(&jp_rb[mid], 400.0, 0.80));
    }

    #[test]
    fn dtmf_modifiers_support_extended_a_to_d_and_comma_pause() {
        // Test A, B, C, D tones (column 4 = 1633 Hz) and 1-second comma pause.
        let samples = gen_dtmf_string_with_modifiers("A,D", 80, 40, 1, 0.46);
        let tone_n = (0.080 * SAMPLE_RATE as f32) as usize; // 3840
        let gap_n = (0.040 * SAMPLE_RATE as f32) as usize; // 1920
        let pause_n = SAMPLE_RATE as usize; // 48000

        assert_eq!(samples.len(), (tone_n + gap_n) * 2 + pause_n);

        // Digit 'A' = 697 + 1633 Hz.
        assert!(block_matches_dual_tone(&samples[480..480 + 1920], 697.0, 1633.0, 0.35));

        // Comma pause region must be silent.
        let pause_start = tone_n + gap_n;
        let pause_energy: f32 = samples[pause_start..pause_start + pause_n]
            .iter()
            .map(|s| s * s)
            .sum();
        assert_eq!(pause_energy, 0.0);

        // Digit 'D' = 941 + 1633 Hz right after comma pause.
        let d_start = pause_start + pause_n;
        assert!(block_matches_dual_tone(
            &samples[d_start + 480..d_start + 480 + 1920],
            941.0,
            1633.0,
            0.35
        ));

        // Verify B (770+1633) and C (852+1633) lowercase as well.
        let bc = gen_dtmf_string("bc", 80, 40, 0.46);
        assert!(block_matches_dual_tone(&bc[480..480 + 1920], 770.0, 1633.0, 0.35));
        let c_start = tone_n + gap_n;
        assert!(block_matches_dual_tone(
            &bc[c_start + 480..c_start + 480 + 1920],
            852.0,
            1633.0,
            0.35
        ));
    }

    #[test]
    fn pulse_dial_synthesizes_10pps_60_40_clicks_zero_as_10_and_comma_pause() {
        let pulse_samples = (0.100 * SAMPLE_RATE as f32) as usize; // 4800
        let break_samples = (0.060 * SAMPLE_RATE as f32) as usize; // 2880
        let inter_digit = (0.150 * SAMPLE_RATE as f32) as usize; // 7200

        // Digit '3' => 3 pulses at 10 PPS + 150 ms inter-digit gap.
        let d3 = gen_pulse_dial_string("3", 2, 0.55);
        assert_eq!(d3.len(), 3 * pulse_samples + inter_digit);

        // Each of the 3 pulses must have break click at offset 0 and make click at offset 60 ms,
        // with silence in the middle of the 60 ms break.
        for p in 0..3 {
            let base = p * pulse_samples;
            let break_peak = d3[base..base + 480]
                .iter()
                .map(|s| s.abs())
                .fold(0.0f32, f32::max);
            let break_mid_e: f32 = d3[base + 1200..base + 2400].iter().map(|s| s * s).sum();
            let make_peak = d3[base + break_samples..base + break_samples + 480]
                .iter()
                .map(|s| s.abs())
                .fold(0.0f32, f32::max);
            assert!(break_peak > 0.20, "pulse {} break click too weak: {}", p, break_peak);
            assert_eq!(break_mid_e, 0.0, "pulse {} break middle must be silent", p);
            assert!(make_peak > 0.12, "pulse {} make click too weak: {}", p, make_peak);
        }

        // Digit '0' => 10 pulses; ',' inserts 1s pause.
        let d0_comma_1 = gen_pulse_dial_string("0,1", 1, 0.50);
        let expected = 10 * pulse_samples + inter_digit + SAMPLE_RATE as usize + pulse_samples + inter_digit;
        assert_eq!(d0_comma_1.len(), expected);
    }
}
