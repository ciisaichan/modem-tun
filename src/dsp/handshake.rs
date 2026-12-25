//! Authentic two-way over-audio ITU-T & Bell dial-up modem handshake protocol engine.
//!
//! Node A (Caller) and Node B (Answerer) physically transmit, detect, and demodulate real
//! telephone signaling across the audio bus (`BlackHole 2ch`, `Virtual Wire`, or real hardware):
//! - ITU-T Q.23 DTMF dialing (`1145141919`) & ringback (`440 + 480 Hz`)
//! - ITU-T V.25 / V.8 `ANSam` (`2100 Hz`, `15 Hz` AM, `450 ms` `180°` phase reversals)
//! - Live ITU-T V.8 `CM` / `JM` capability frames over real **V.21 300 bps** FSK
//! - Era-authentic **Bell 103/202**, **V.22bis (`USB1`/`S1`/`SB1`)**, and **V.32 (`AA`/`AC` 600+3000 Hz)**
//! - Live **ITU-T V.34 `L1/L2` 21-tone 150 Hz comb** line probing (`150..3750 Hz`, omitting
//!   `900, 1200, 1800, 2400 Hz`) with real out-of-tone notch SNR estimation (dB)
//! - Broadband RRC QAM/FSK equalizer training (`TRN`) and genuine `NO CARRIER` timeout handling.

use std::f32::consts::TAU;
use std::f64::consts::TAU as TAU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ringbuf::traits::{Consumer, Observer, Producer};

use crate::config::{HandshakeStyle, ModemPreset, NodeRole, Vx1Tier, Vx2Profile};
use crate::dsp::framing::FLAG_CTRL;
use crate::dsp::fsk::{FskDemodulator, FskModulator, FskProfile};
use crate::dsp::modem::{
    build_tx_rx_modems, build_tx_rx_modems_for_session, ModemDemodulator, ModemModulator,
};
use crate::dsp::ofdm::{
    analyze_vx2_sounder, gen_vx2_sounder, OfdmDemodulator, OfdmModulator, Vx2LineProbeResult,
};
use crate::dsp::SAMPLE_RATE;
use crate::telemetry::SharedTelemetry;

/// Default phone number dialed during the modem handshake sequence.
pub const DIAL_NUMBER: &str = "1145141919";

/// Exact ITU-T V.34 L1/L2 comb tone multipliers (`k * 150 Hz` from 150 Hz to 3750 Hz,
/// omitting `k = 6, 8, 12, 16` i.e. `900, 1200, 1800, 2400 Hz`).
const V34_ACTIVE_HARMONICS: [usize; 21] = [
    1, 2, 3, 4, 5, 7, 9, 10, 11, 13, 14, 15, 17, 18, 19, 20, 21, 22, 23, 24, 25,
];
const V34_NOTCH_HARMONICS: [usize; 4] = [6, 8, 12, 16];

/// `V.X1 HyperBand v1.0` wideband comb probe harmonics (`k * 500 Hz` across `0.5..19.5 kHz`):
/// 31 active tones + 8 silent notches split across 4 subbands (exact integer bins in 960-sample DFT).
const VX1_LOW_ACTIVE: [usize; 6] = [1, 2, 3, 5, 6, 7]; // 0.5..3.5 kHz
const VX1_LOW_NOTCH: [usize; 1] = [4]; // 2.0 kHz
const VX1_MID_ACTIVE: [usize; 11] = [9, 10, 11, 13, 14, 15, 17, 18, 19, 20, 21]; // 4.5..10.5 kHz
const VX1_MID_NOTCH: [usize; 4] = [8, 12, 16, 22]; // 4, 6, 8, 11 kHz
const VX1_UPPER_ACTIVE: [usize; 10] = [23, 24, 25, 26, 27, 29, 30, 31, 32, 33]; // 11.5..16.5 kHz
const VX1_UPPER_NOTCH: [usize; 1] = [28]; // 14.0 kHz
const VX1_ULTRA_ACTIVE: [usize; 4] = [35, 36, 37, 39]; // 17.5..19.5 kHz
const VX1_ULTRA_NOTCH: [usize; 2] = [34, 38]; // 17.0, 19.0 kHz

const VX1_ALL_ACTIVE_COUNT: usize = 31;

/// Resolved handshake variant determined by `(HandshakeStyle, ModemPreset)`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum HandshakeMode {
    /// Bell 103 / V.21 / Bell 202 era carrier answer + live FSK ACK.
    LegacyFsk,
    /// ITU-T V.22 / V.22bis: 2100 Hz ANS -> USB1 (2400+1800 Hz) -> S1 (1200 Hz) -> SB1.
    V22bis,
    /// ITU-T V.32: 2100 Hz ANS -> AA (1800 Hz) -> AC (600+3000 Hz) -> R1/R2 -> TRN/B1.
    V32,
    /// Iconic ITU-T V.8 + V.34: ANSam -> V.21 CM/JM -> Tone A/B + L1/L2 21-tone comb -> TRN.
    ClassicV8V34,
    /// Original `V.X1-HS v1.0`: X-WAKE -> X-ANS -> X-CHIRP (0.3-20 kHz) -> 31-tone comb -> QPSK X-NEG -> X-TRN.
    Vx1HyperBand,
    /// Original `V.X2-HS v2.0`: X2-WAKE -> X2-ANS -> 0.3-21k chirp + 8-sym 228-tone OFDM Sounder -> QPSK-OFDM X2-NEG -> X2-TRN.
    Vx2HyperOfdm,
}

fn resolve_handshake_mode(style: HandshakeStyle, preset: ModemPreset) -> HandshakeMode {
    match style {
        HandshakeStyle::ClassicV8V34 => HandshakeMode::ClassicV8V34,
        HandshakeStyle::Auto | HandshakeStyle::Off => match preset {
            ModemPreset::Bell103 | ModemPreset::V21 | ModemPreset::Bell202 => {
                HandshakeMode::LegacyFsk
            }
            ModemPreset::V22 | ModemPreset::V22bis => HandshakeMode::V22bis,
            ModemPreset::V32_4800 | ModemPreset::V32_9600 => HandshakeMode::V32,
            ModemPreset::V29_9600 => HandshakeMode::ClassicV8V34,
            ModemPreset::Vx1HyperBand => HandshakeMode::Vx1HyperBand,
            ModemPreset::Vx2HyperOfdm => HandshakeMode::Vx2HyperOfdm,
        },
    }
}

/// Multi-subband line quality report produced by the `V.X1-HS v1.0` 31-tone wideband comb probe.
#[derive(Clone, Debug)]
pub struct Vx1LineProbeResult {
    pub snr_low_db: f32,
    pub snr_mid_db: f32,
    pub snr_upper_db: f32,
    pub snr_ultra_db: f32,
    pub overall_snr_db: f32,
    /// Highest usable frequency in Hz before rolloff (> 16 dB drop vs low band) or noise floor.
    pub fmax_hz: f32,
}

impl Vx1LineProbeResult {
    /// Recommend the highest sustainable `V.X1 HyperBand` tier calibrated to uncoded QAM BER margins.
    pub fn recommended_tier(&self) -> Vx1Tier {
        if self.fmax_hz >= 19_000.0 && self.snr_ultra_db >= 22.0 && self.overall_snr_db >= 25.0 {
            Vx1Tier::T4Turbo80k
        } else if self.fmax_hz >= 16_000.0
            && self.snr_upper_db >= 19.5
            && self.overall_snr_db >= 21.5
        {
            Vx1Tier::T3HiFi60k
        } else if self.fmax_hz >= 10_500.0 && self.snr_mid_db >= 17.5 {
            Vx1Tier::T2Wide32k
        } else if self.fmax_hz >= 10_500.0 && self.snr_mid_db >= 8.0 {
            Vx1Tier::T1Robust16k
        } else {
            Vx1Tier::VbPstn4800
        }
    }
}

/// Outcome returned when a live two-way handshake succeeds.
#[derive(Clone, Debug, Default)]
pub struct HandshakeOutcome {
    #[allow(dead_code)]
    pub measured_snr_db: Option<f32>,
    #[allow(dead_code)]
    pub measured_fmax_hz: Option<f32>,
    pub negotiated_vx1_tier: Option<Vx1Tier>,
    pub negotiated_vx2_profile: Option<Vx2Profile>,
}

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

// ============================================================================
// Real Acoustic Detectors (Parseval-Normalized DFT / Goertzel & V.34 Comb SNR)
// ============================================================================

/// Compute exact single-frequency DFT power normalized by Parseval's identity so a pure sine
/// wave returns `dft_power(x, f) == sum(x^2)`.
pub fn dft_power(samples: &[f32], freq_hz: f64, sr: f64) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let w = TAU64 * freq_hz / sr;
    let mut re = 0.0f64;
    let mut im = 0.0f64;
    for (n, &x) in samples.iter().enumerate() {
        let ang = w * (n as f64);
        re += (x as f64) * ang.cos();
        im += (x as f64) * ang.sin();
    }
    (2.0 * (re * re + im * im) / samples.len() as f64) as f32
}

#[inline]
fn block_energy_and_rms(samples: &[f32]) -> (f32, f32) {
    let e: f32 = samples.iter().map(|s| s * s).sum();
    let rms = (e / samples.len().max(1) as f32).sqrt();
    (e, rms)
}

/// Detect whether a single target tone (e.g. `2100 Hz ANSam`, `2225 Hz`, `1800 Hz AA`) dominates the block.
pub fn block_matches_single_tone(samples: &[f32], freq_hz: f64, min_ratio: f32) -> bool {
    let (total_e, rms) = block_energy_and_rms(samples);
    if rms < 0.015 {
        return false;
    }
    let p = dft_power(samples, freq_hz, SAMPLE_RATE as f64);
    (p / (total_e + 1e-9)) >= min_ratio
}

/// Detect whether two tones (e.g. V.32 `AC` `600 + 3000 Hz` or V.22bis `USB1` `2400 + 1800 Hz`)
/// are simultaneously present in the block.
pub fn block_matches_dual_tone(samples: &[f32], f1: f64, f2: f64, min_each_ratio: f32) -> bool {
    let (total_e, rms) = block_energy_and_rms(samples);
    if rms < 0.015 {
        return false;
    }
    let sr = SAMPLE_RATE as f64;
    let p1 = dft_power(samples, f1, sr) / (total_e + 1e-9);
    let p2 = dft_power(samples, f2, sr) / (total_e + 1e-9);
    p1 >= min_each_ratio && p2 >= min_each_ratio
}

/// Detect any valid ITU-T Q.23 DTMF digit pair in a 20 ms block.
pub fn block_matches_dtmf(samples: &[f32]) -> bool {
    let (total_e, rms) = block_energy_and_rms(samples);
    if rms < 0.018 {
        return false;
    }
    let sr = SAMPLE_RATE as f64;
    let rows = [697.0, 770.0, 852.0, 941.0];
    let cols = [1209.0, 1336.0, 1477.0];
    let max_row = rows
        .iter()
        .map(|&f| dft_power(samples, f, sr) / (total_e + 1e-9))
        .fold(0.0f32, f32::max);
    let max_col = cols
        .iter()
        .map(|&f| dft_power(samples, f, sr) / (total_e + 1e-9))
        .fold(0.0f32, f32::max);
    max_row >= 0.22 && max_col >= 0.22
}

/// Analyze a `1920`-sample (`40 ms`, exact `25 Hz` DFT bin grid) block for the ITU-T V.34
/// 21-tone 150 Hz comb and estimate real full-channel SNR (dB) from the 4 omitted notch tones
/// (`900, 1200, 1800, 2400 Hz`).
pub fn analyze_v34_comb_block(samples: &[f32]) -> Option<f32> {
    if samples.len() < 1920 {
        return None;
    }
    let block = &samples[..1920];
    let (total_e, rms) = block_energy_and_rms(block);
    if rms < 0.015 {
        return None;
    }

    let sr = SAMPLE_RATE as f64;
    let mut active_sum = 0.0f32;
    for &h in &V34_ACTIVE_HARMONICS {
        active_sum += dft_power(block, (h as f64) * 150.0, sr);
    }

    let mut notch_sum = 0.0f32;
    for &h in &V34_NOTCH_HARMONICS {
        notch_sum += dft_power(block, (h as f64) * 150.0, sr);
    }

    let mean_active = active_sum / V34_ACTIVE_HARMONICS.len() as f32;
    let mean_notch = notch_sum / V34_NOTCH_HARMONICS.len() as f32;

    // Require strong comb energy concentration and clear notch contrast.
    if (active_sum / (total_e + 1e-9)) < 0.22 || mean_active < mean_notch * 3.5 {
        return None;
    }

    // Because `1920` samples has `960` positive DFT bins, full-band noise energy is `960 * mean_notch`.
    let sig_e = (active_sum - (V34_ACTIVE_HARMONICS.len() as f32) * mean_notch).max(1e-9);
    let noise_e = (960.0 * mean_notch).max(1e-9);
    let snr_db = (10.0 * (sig_e / noise_e).log10()).clamp(0.0, 50.0);
    Some(snr_db)
}

/// Raw per-subband active/notch power measurement from one `960`-sample (`20 ms`) `X-PROBE` block.
#[derive(Clone, Copy, Debug)]
struct Vx1RawBlockStats {
    low_act: f32,
    low_not: f32,
    mid_act: f32,
    mid_not: f32,
    upper_act: f32,
    upper_not: f32,
    ultra_act: f32,
    ultra_not: f32,
    all_act_sum: f32,
    all_not_mean: f32,
}

/// Compute Hann-windowed tone mean-square power (`A^2 / 2` for a pure sine) over `samples`.
///
/// A Hann window suppresses out-of-bin spectral leakage by >60 dB at `±500 Hz` even under
/// `±100 ppm` hardware crystal mismatch between independent TX/RX audio devices.
fn hann_tone_power(samples: &[f32], freq_hz: f64, sr: f64) -> f32 {
    let n = samples.len();
    if n == 0 {
        return 0.0;
    }
    let w = TAU64 * freq_hz / sr;
    let wn = TAU64 / n as f64;
    let mut re = 0.0f64;
    let mut im = 0.0f64;
    let mut sum_w = 0.0f64;
    for (i, &x) in samples.iter().enumerate() {
        let win = 0.5 * (1.0 - (wn * i as f64).cos());
        let xw = (x as f64) * win;
        let ang = w * (i as f64);
        re += xw * ang.cos();
        im += xw * ang.sin();
        sum_w += win;
    }
    (2.0 * (re * re + im * im) / (sum_w * sum_w).max(1e-12)) as f32
}

fn measure_vx1_comb_raw(samples: &[f32]) -> Option<Vx1RawBlockStats> {
    if samples.len() < 960 {
        return None;
    }
    let block = &samples[..960];
    let (total_e, rms) = block_energy_and_rms(block);
    if rms < 0.012 {
        return None;
    }
    let mean_sq = total_e / block.len() as f32;

    let sr = SAMPLE_RATE as f64;
    let mean_h = |hs: &[usize]| -> (f32, f32) {
        let mut sum = 0.0f32;
        for &h in hs {
            sum += hann_tone_power(block, (h as f64) * 500.0, sr);
        }
        (sum, sum / hs.len() as f32)
    };

    let (low_s, low_act) = mean_h(&VX1_LOW_ACTIVE);
    let (low_ns, low_not) = mean_h(&VX1_LOW_NOTCH);
    let (mid_s, mid_act) = mean_h(&VX1_MID_ACTIVE);
    let (mid_ns, mid_not) = mean_h(&VX1_MID_NOTCH);
    let (upper_s, upper_act) = mean_h(&VX1_UPPER_ACTIVE);
    let (upper_ns, upper_not) = mean_h(&VX1_UPPER_NOTCH);
    let (ultra_s, ultra_act) = mean_h(&VX1_ULTRA_ACTIVE);
    let (ultra_ns, ultra_not) = mean_h(&VX1_ULTRA_NOTCH);

    // Reject single tones (X-WAKE), dual tones (DTMF/X-ANS), and chirps: a true wideband comb
    // excites at least 4 of the 6 low-band reference tones simultaneously (even under PSTN filtering!).
    let low_tones: [f32; 6] = VX1_LOW_ACTIVE.map(|h| hann_tone_power(block, (h as f64) * 500.0, sr));
    let low_peak = low_tones.iter().copied().fold(0.0f32, f32::max);
    let active_low_count = low_tones
        .iter()
        .filter(|&&p| p >= low_peak * 0.22 && p > low_not * 2.0)
        .count();
    if active_low_count < 4 {
        return None;
    }

    let all_act_sum = low_s + mid_s + upper_s + ultra_s;
    let all_act_mean = all_act_sum / VX1_ALL_ACTIVE_COUNT as f32;
    let all_not_mean = (low_ns + mid_ns + upper_ns + ultra_ns) / 8.0;

    // Require clear comb concentration and active-to-notch contrast (also works if PSTN filtered!).
    let energy_ratio = all_act_sum / (mean_sq + 1e-9);
    let has_contrast = all_act_mean > all_not_mean * 3.0 || low_act > low_not * 3.0;
    if energy_ratio < 0.20 || !has_contrast {
        return None;
    }

    Some(Vx1RawBlockStats {
        low_act,
        low_not,
        mid_act,
        mid_not,
        upper_act,
        upper_not,
        ultra_act,
        ultra_not,
        all_act_sum,
        all_not_mean,
    })
}

fn finalize_vx1_probe(blocks: &[Vx1RawBlockStats]) -> Vx1LineProbeResult {
    // Trim first and last detected blocks when enough interior blocks exist so burst ramp edges
    // cannot leak broadband energy into the notch bins.
    let slice = if blocks.len() >= 4 {
        &blocks[1..blocks.len() - 1]
    } else {
        blocks
    };
    let n = slice.len().max(1) as f32;
    let low_act = slice.iter().map(|b| b.low_act).sum::<f32>() / n;
    let low_not = slice.iter().map(|b| b.low_not).sum::<f32>() / n;
    let mid_act = slice.iter().map(|b| b.mid_act).sum::<f32>() / n;
    let mid_not = slice.iter().map(|b| b.mid_not).sum::<f32>() / n;
    let upper_act = slice.iter().map(|b| b.upper_act).sum::<f32>() / n;
    let upper_not = slice.iter().map(|b| b.upper_not).sum::<f32>() / n;
    let ultra_act = slice.iter().map(|b| b.ultra_act).sum::<f32>() / n;
    let ultra_not = slice.iter().map(|b| b.ultra_not).sum::<f32>() / n;
    let all_act_sum = slice.iter().map(|b| b.all_act_sum).sum::<f32>() / n;
    let all_not_mean = slice.iter().map(|b| b.all_not_mean).sum::<f32>() / n;

    // For a 960-sample Hann window (ENBW = 1.5 bins), each notch measures `(3 / 960) * sigma_n^2`,
    // so full-band white noise variance is exactly `320.0 * mean_notch_power`.
    let sub_snr = |act: f32, not: f32| -> f32 {
        let sig = (VX1_ALL_ACTIVE_COUNT as f32 * (act - not)).max(1e-12);
        let noise = (320.0 * not).max(1e-12);
        (10.0 * (sig / noise).log10()).clamp(0.0, 50.0)
    };

    let snr_low_db = sub_snr(low_act, low_not);
    let snr_mid_db = sub_snr(mid_act, mid_not);
    let snr_upper_db = sub_snr(upper_act, upper_not);
    let snr_ultra_db = sub_snr(ultra_act, ultra_not);

    let overall_sig = (all_act_sum - VX1_ALL_ACTIVE_COUNT as f32 * all_not_mean).max(1e-12);
    let overall_noise = (320.0 * all_not_mean).max(1e-12);
    let overall_snr_db = (10.0 * (overall_sig / overall_noise).log10()).clamp(0.0, 50.0);

    // Measure high-band attenuation relative to the reference low band (`0.5..3.5 kHz`) to find `fmax`.
    let ref_pow = low_act.max(1e-12);
    let mid_drop_db = 10.0 * (mid_act.max(1e-12) / ref_pow).log10();
    let upper_drop_db = 10.0 * (upper_act.max(1e-12) / ref_pow).log10();
    let ultra_drop_db = 10.0 * (ultra_act.max(1e-12) / ref_pow).log10();

    let fmax_hz = if mid_drop_db < -16.0 {
        3_500.0
    } else if upper_drop_db < -16.0 {
        11_000.0
    } else if ultra_drop_db < -18.0 {
        16_500.0
    } else {
        19_500.0
    };

    Vx1LineProbeResult {
        snr_low_db,
        snr_mid_db,
        snr_upper_db,
        snr_ultra_db,
        overall_snr_db,
        fmax_hz,
    }
}

/// Analyze a slice of `X-PROBE` wideband comb samples (averaging all valid `960`-sample blocks).
#[allow(dead_code)]
pub fn analyze_vx1_comb_samples(samples: &[f32]) -> Option<Vx1LineProbeResult> {
    let mut stats = Vec::new();
    for chunk in samples.chunks_exact(960) {
        if let Some(st) = measure_vx1_comb_raw(chunk) {
            stats.push(st);
        }
    }
    if stats.is_empty() {
        None
    } else {
        Some(finalize_vx1_probe(&stats))
    }
}

// ============================================================================
// Interactive Two-Way Audio Handshake Runners (Caller & Answerer)
// ============================================================================

/// Helper struct providing non-overflowing TX/RX audio I/O during handshake phases.
struct HandshakeIo<'a> {
    tx: &'a mut ringbuf::HeapProd<f32>,
    rx: &'a mut ringbuf::HeapCons<f32>,
    rx_channel_idx: usize,
    is_node_b: bool,
    /// When > 0 (acoustic mono modes), wait for TX playback + room echo tail before arming RX.
    echo_blank_ms: u64,
    telemetry: &'a SharedTelemetry,
    stop: &'a Arc<AtomicBool>,
}

impl<'a> HandshakeIo<'a> {
    /// Transmit `samples` while continuously draining `rx` into the visualizer so buffers never stall.
    ///
    /// When `echo_blank_ms > 0` (real speaker + mic mono modes), waits until TX audio has drained
    /// from the output ring buffer plus the acoustic echo tail so local speaker echo never false-triggers RX.
    fn tx_and_drain(&mut self, samples: &[f32]) -> bool {
        let mut idx = 0;
        let mut rx_chunk = [0.0f32; 256];
        while idx < samples.len() {
            if self.stop.load(Ordering::Relaxed) {
                return false;
            }
            let end = (idx + 240).min(samples.len());
            let pushed = self.tx.push_slice(&samples[idx..end]);
            idx += pushed;

            let mut n = 0;
            while n < rx_chunk.len() {
                if let Some(s) = self.rx.try_pop() {
                    rx_chunk[n] = s;
                    n += 1;
                } else {
                    break;
                }
            }
            if n > 0 {
                self.telemetry
                    .push_waveform(self.rx_channel_idx, &rx_chunk[..n]);
            }
            if pushed == 0 {
                thread::sleep(Duration::from_millis(3));
            }
        }

        if self.echo_blank_ms > 0 {
            // Wait for TX output ring buffer to drain so the speaker actually finished playing.
            let drain_deadline = Instant::now() + Duration::from_secs(3);
            while !self.tx.is_empty() && Instant::now() < drain_deadline {
                if self.stop.load(Ordering::Relaxed) {
                    return false;
                }
                let _ = self.read_rx_chunk(&mut rx_chunk);
                thread::sleep(Duration::from_millis(3));
            }
            // Discard remaining OS buffer + room reverberation tail.
            if !self.sleep_and_drain(self.echo_blank_ms) {
                return false;
            }
        }
        true
    }

    /// Wait for `ms` milliseconds while draining RX audio into the oscilloscope & FFT.
    fn sleep_and_drain(&mut self, ms: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(ms);
        let mut rx_chunk = [0.0f32; 256];
        while Instant::now() < deadline {
            if self.stop.load(Ordering::Relaxed) {
                return false;
            }
            let mut n = 0;
            while n < rx_chunk.len() {
                if let Some(s) = self.rx.try_pop() {
                    rx_chunk[n] = s;
                    n += 1;
                } else {
                    break;
                }
            }
            if n > 0 {
                self.telemetry.push_waveform(self.rx_channel_idx, &rx_chunk[..n]);
            } else {
                thread::sleep(Duration::from_millis(3));
            }
        }
        true
    }

    /// Pull up to `buf.len()` samples from RX, updating live oscilloscope & FFT.
    fn read_rx_chunk(&mut self, buf: &mut [f32]) -> usize {
        let mut n = 0;
        while n < buf.len() {
            if let Some(s) = self.rx.try_pop() {
                buf[n] = s;
                n += 1;
            } else {
                break;
            }
        }
        if n > 0 {
            self.telemetry.push_waveform(self.rx_channel_idx, &buf[..n]);
        }
        n
    }

    /// Wait until a block predicate matches for `required_hits` consecutive `block_len`-sample blocks.
    fn wait_for_blocks<F>(
        &mut self,
        block_len: usize,
        required_hits: usize,
        timeout: Duration,
        mut matcher: F,
    ) -> Result<(), String>
    where
        F: FnMut(&[f32]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut accum = Vec::with_capacity(block_len * 2);
        let mut chunk = [0.0f32; 256];
        let mut hits = 0usize;

        while Instant::now() < deadline {
            if self.stop.load(Ordering::Relaxed) {
                return Err("Aborted by hang-up".to_string());
            }
            let n = self.read_rx_chunk(&mut chunk);
            if n == 0 {
                thread::sleep(Duration::from_millis(3));
                continue;
            }
            accum.extend_from_slice(&chunk[..n]);
            while accum.len() >= block_len {
                let matched = matcher(&accum[..block_len]);
                accum.drain(0..block_len);
                if matched {
                    hits += 1;
                    if hits >= required_hits {
                        return Ok(());
                    }
                } else {
                    hits = 0;
                }
            }
        }
        Err("Timed out waiting for peer signal".to_string())
    }

    /// Wait for a V.34 21-tone comb and return its median/mean measured SNR (dB).
    fn wait_for_v34_comb(&mut self, timeout: Duration) -> Result<f32, String> {
        let deadline = Instant::now() + timeout;
        let mut accum = Vec::with_capacity(4096);
        let mut chunk = [0.0f32; 256];
        let mut snr_readings = Vec::new();

        while Instant::now() < deadline {
            if self.stop.load(Ordering::Relaxed) {
                return Err("Aborted by hang-up".to_string());
            }
            let n = self.read_rx_chunk(&mut chunk);
            if n == 0 {
                thread::sleep(Duration::from_millis(3));
                continue;
            }
            accum.extend_from_slice(&chunk[..n]);
            while accum.len() >= 1920 {
                if let Some(snr) = analyze_v34_comb_block(&accum[..1920]) {
                    snr_readings.push(snr);
                    if snr_readings.len() >= 4 {
                        let avg = snr_readings.iter().sum::<f32>() / snr_readings.len() as f32;
                        return Ok(avg);
                    }
                } else if !snr_readings.is_empty() && snr_readings.len() >= 2 {
                    let avg = snr_readings.iter().sum::<f32>() / snr_readings.len() as f32;
                    return Ok(avg);
                }
                accum.drain(0..1920);
            }
        }
        Err("Timed out waiting for V.34 L1/L2 comb probe".to_string())
    }

    /// Wait for the `V.X1-HS v1.0` 31-tone wideband comb and average up to 8 clean `960`-sample blocks.
    fn wait_for_vx1_comb(&mut self, timeout: Duration) -> Result<Vx1LineProbeResult, String> {
        let deadline = Instant::now() + timeout;
        let mut accum = Vec::with_capacity(4096);
        let mut chunk = [0.0f32; 256];
        let mut stats = Vec::new();

        while Instant::now() < deadline {
            if self.stop.load(Ordering::Relaxed) {
                return Err("Aborted by hang-up".to_string());
            }
            let n = self.read_rx_chunk(&mut chunk);
            if n == 0 {
                thread::sleep(Duration::from_millis(3));
                continue;
            }
            accum.extend_from_slice(&chunk[..n]);
            while accum.len() >= 960 {
                if let Some(st) = measure_vx1_comb_raw(&accum[..960]) {
                    stats.push(st);
                    if stats.len() >= 8 {
                        return Ok(finalize_vx1_probe(&stats));
                    }
                } else if stats.len() >= 3 {
                    return Ok(finalize_vx1_probe(&stats));
                }
                accum.drain(0..960);
            }
        }
        if stats.len() >= 2 {
            return Ok(finalize_vx1_probe(&stats));
        }
        Err("Timed out waiting for V.X1 wideband comb probe".to_string())
    }

    /// Wait for the `V.X2-HS v2.0` 8-symbol repeated 228-tone OFDM wideband channel sounder.
    fn wait_for_vx2_sounder(&mut self, timeout: Duration) -> Result<Vx2LineProbeResult, String> {
        let deadline = Instant::now() + timeout;
        let mut accum = Vec::with_capacity(12_000);
        let mut chunk = [0.0f32; 256];
        let mut since_check = 0usize;

        while Instant::now() < deadline {
            if self.stop.load(Ordering::Relaxed) {
                return Err("Aborted by hang-up".to_string());
            }
            let n = self.read_rx_chunk(&mut chunk);
            if n == 0 {
                thread::sleep(Duration::from_millis(3));
                continue;
            }
            accum.extend_from_slice(&chunk[..n]);
            since_check += n;
            // Once enough audio for the ~100 ms sounder is buffered, scan every ~20 ms.
            if accum.len() >= 5_600 && since_check >= 1_024 {
                since_check = 0;
                if let Some(res) = analyze_vx2_sounder(&accum) {
                    return Ok(res);
                }
                // Keep a rolling 180 ms window so earlier chirp audio slides out cleanly.
                if accum.len() > 9_000 {
                    let drop_n = accum.len() - 7_200;
                    accum.drain(0..drop_n);
                }
            }
        }
        Err("Timed out waiting for V.X2 OFDM wideband sounder".to_string())
    }

    /// Receive a valid `FLAG_CTRL` handshake frame using the provided live demodulator.
    fn recv_ctrl_frame(
        &mut self,
        demod: &mut dyn ModemDemodulator,
        dir_label: &'static str,
        timeout: Duration,
    ) -> Result<String, String> {
        let deadline = Instant::now() + timeout;
        let mut chunk = [0.0f32; 256];

        while Instant::now() < deadline {
            if self.stop.load(Ordering::Relaxed) {
                return Err("Aborted by hang-up".to_string());
            }
            let n = self.read_rx_chunk(&mut chunk);
            if n == 0 {
                thread::sleep(Duration::from_millis(3));
                continue;
            }
            let out = demod.process_samples(&chunk[..n]);
            if !out.constellation_points.is_empty() {
                self.telemetry
                    .update_node(self.is_node_b, |node| node.push_constellation(&out.constellation_points));
            }
            for frame in out.frames {
                if frame.crc_ok && frame.flags == FLAG_CTRL {
                    let msg = String::from_utf8_lossy(&frame.payload).into_owned();
                    self.telemetry
                        .update_node(self.is_node_b, |node| node.record_rx_ok(frame.payload.len()));
                    self.telemetry.record_packet(
                        dir_label,
                        "CTRL",
                        msg.clone(),
                        frame.payload.len(),
                        frame.airtime_ms,
                        true,
                    );
                    // In echo-blanked mono mode, pause briefly before replying so the sender's
                    // post-TX echo blanking window has finished and its RX is open.
                    if self.echo_blank_ms > 0 {
                        let _ = self.sleep_and_drain(self.echo_blank_ms);
                    }
                    return Ok(msg);
                }
            }
        }
        Err("Timed out waiting for control frame".to_string())
    }

    /// Send a real `FLAG_CTRL` frame using the given modulator (plus short trailing guard silence).
    fn send_ctrl_frame(&mut self, modulator: &mut dyn ModemModulator, text: &str) -> bool {
        let payload = text.as_bytes();
        self.telemetry
            .update_node(self.is_node_b, |node| node.record_tx(payload.len()));
        let mut pcm = modulator.modulate_frame(FLAG_CTRL, payload);
        pcm.extend(std::iter::repeat_n(0.0f32, 360));
        self.tx_and_drain(&pcm)
    }
}

/// Execute the real **Caller (Originate)** two-way over-audio handshake state machine.
#[allow(clippy::too_many_arguments)]
pub fn run_caller_handshake(
    preset: ModemPreset,
    style: HandshakeStyle,
    dial_number: &str,
    dtmf_duration_ms: u32,
    echo_blank_ms: u64,
    tx: &mut ringbuf::HeapProd<f32>,
    rx: &mut ringbuf::HeapCons<f32>,
    rx_channel_idx: usize,
    telemetry: &SharedTelemetry,
    stop: &Arc<AtomicBool>,
    wait_answer_timeout: Duration,
) -> Result<HandshakeOutcome, String> {
    let mode = resolve_handshake_mode(style, preset);
    let mut io = HandshakeIo {
        tx,
        rx,
        rx_channel_idx,
        is_node_b: false,
        echo_blank_ms,
        telemetry,
        stop,
    };

    // Step 0: Dial tone + DTMF digits (default 1145141919, customizable live via ATDT).
    let effective_num = if dial_number.trim().is_empty() {
        DIAL_NUMBER
    } else {
        dial_number.trim()
    };
    telemetry.set_handshake_stage(format!("DTMF {}", effective_num));
    telemetry.push_log(format!(
        "Caller: Dialing {} ({:?} handshake for {})...",
        effective_num,
        mode,
        preset.label()
    ));
    let dtmf = gen_dial_tone_and_dtmf_with_duration(effective_num, dtmf_duration_ms);
    if !io.tx_and_drain(&dtmf) {
        return Err("Aborted during dialing".to_string());
    }

    match mode {
        HandshakeMode::LegacyFsk => {
            let ans_freq = if preset == ModemPreset::Bell103 {
                2225.0
            } else {
                2100.0
            };
            telemetry.set_handshake_stage(format!("Wait Answer ({:.0} Hz)", ans_freq));
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_single_tone(b, ans_freq, 0.35)
            })
            .map_err(|_| format!("No {:.0} Hz answer tone detected", ans_freq))?;
            telemetry.push_log(format!("Caller: Detected {:.0} Hz answer tone", ans_freq));
            // Wait for Answerer's 850 ms answer tone + post-TX echo blanking to finish before sending CM.
            if !io.sleep_and_drain(840 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Exchange live FSK CM/JM confirmation frames.
            telemetry.set_handshake_stage(format!("FSK Sync ({})", preset.label()));
            let mut fsk_tx = FskModulator::new(FskProfile::for_standard(preset, false));
            let mut fsk_rx = FskDemodulator::new(FskProfile::for_standard(preset, true));
            let cm_text = format!("V.8 CM {:?}", preset);

            let mut got_jm = false;
            for attempt in 0..2 {
                if !io.send_ctrl_frame(&mut fsk_tx, &cm_text) {
                    return Err("Aborted".to_string());
                }
                let wait = if preset.bitrate_bps() <= 300 {
                    Duration::from_millis(4500 + io.echo_blank_ms * 2)
                } else {
                    Duration::from_millis(2500 + io.echo_blank_ms * 2)
                };
                if let Ok(jm) = io.recv_ctrl_frame(&mut fsk_rx, "B -> A", wait) {
                    telemetry.push_log(format!("Caller: RX {}", jm));
                    got_jm = true;
                    break;
                }
                if attempt == 0 {
                    telemetry.push_log("Caller: Retrying FSK handshake frame...");
                }
            }
            if !got_jm {
                return Err("FSK handshake ACK timed out".to_string());
            }
            let _ = io.sleep_and_drain(120);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::V22bis => {
            telemetry.set_handshake_stage("Wait V.25 ANS (2100 Hz)");
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_single_tone(b, 2100.0, 0.35)
            })
            .map_err(|_| "No 2100 Hz V.25 answer tone detected".to_string())?;
            telemetry.push_log("Caller: Detected V.25 ANS (2100 Hz)");

            // Detect Answerer's USB1 (2400 Hz + 1800 Hz guard tone).
            telemetry.set_handshake_stage("Wait V.22bis USB1 (2400+1800 Hz)");
            io.wait_for_blocks(960, 3, Duration::from_secs(3), |b| {
                block_matches_dual_tone(b, 2400.0, 1800.0, 0.14)
            })
            .map_err(|_| "No V.22bis USB1 (2400+1800 Hz) detected".to_string())?;
            telemetry.push_log("Caller: Detected V.22bis USB1 (2400 Hz + 1800 Hz guard)");
            // Wait for Answerer's 580 ms USB1 + post-TX echo blanking to complete.
            if !io.sleep_and_drain(560 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Send S1 (1200 Hz double-dibit 00/11) + live V.22 1200 Hz CM frame.
            telemetry.set_handshake_stage("V.22bis S1 -> SB1");
            let s1 = gen_v22bis_s1(0.14, false);
            if !io.tx_and_drain(&s1) {
                return Err("Aborted".to_string());
            }
            let (mut tx_m, mut rx_m) = build_tx_rx_modems(ModemPreset::V22, NodeRole::Caller);
            let cm = format!("V.22bis S1/CM [{}]", preset.label());
            if !io.send_ctrl_frame(tx_m.as_mut(), &cm) {
                return Err("Aborted".to_string());
            }
            let jm = io
                .recv_ctrl_frame(
                    rx_m.as_mut(),
                    "B -> A",
                    Duration::from_millis(2600 + io.echo_blank_ms * 3),
                )
                .map_err(|_| "V.22bis JM/SB1 response timed out".to_string())?;
            telemetry.push_log(format!("Caller: RX {}", jm));

            // Transmit SB1 scrambled 1s RRC training.
            telemetry.set_handshake_stage("V.22bis SB1 Training");
            let sb1 = gen_broadband_trn(preset, NodeRole::Caller);
            let _ = io.tx_and_drain(&sb1);
            let _ = io.sleep_and_drain(150);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::V32 => {
            telemetry.set_handshake_stage("Wait V.25 ANS (2100 Hz)");
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_single_tone(b, 2100.0, 0.35)
            })
            .map_err(|_| "No 2100 Hz V.25 answer tone detected".to_string())?;
            telemetry.push_log("Caller: Detected V.25 ANS (2100 Hz)");
            // Wait for Answerer's 900 ms ANS + post-TX echo blanking to finish before sending AA.
            if !io.sleep_and_drain(880 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Transmit AA (1800 Hz) and listen for Answerer's AC (600 + 3000 Hz dual-tone).
            telemetry.set_handshake_stage("V.32 AA (1800) -> AC (600+3000)");
            let aa = gen_single_tone(1800.0, if io.echo_blank_ms > 0 { 0.48 } else { 0.34 }, 0.44);
            if !io.tx_and_drain(&aa) {
                return Err("Aborted".to_string());
            }
            io.wait_for_blocks(960, 3, Duration::from_secs(4), |b| {
                block_matches_dual_tone(b, 600.0, 3000.0, 0.16)
            })
            .map_err(|_| "No V.32 AC (600+3000 Hz) detected".to_string())?;
            telemetry.push_log("Caller: Detected V.32 AC (600 + 3000 Hz)");
            // Wait for Answerer's 550 ms AC + post-TX echo blanking before sending R1/R2.
            if !io.sleep_and_drain(540 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Live V.32 R1/R2 -> R3/E rate negotiation over V.32 4800 QPSK.
            telemetry.set_handshake_stage("V.32 R1/R2 -> R3/E");
            let (mut tx_m, mut rx_m) = build_tx_rx_modems(ModemPreset::V32_4800, NodeRole::Caller);
            let r1 = format!("V.32 R1/R2 [{}]", preset.label());
            if !io.send_ctrl_frame(tx_m.as_mut(), &r1) {
                return Err("Aborted".to_string());
            }
            let r3 = io
                .recv_ctrl_frame(
                    rx_m.as_mut(),
                    "B -> A",
                    Duration::from_millis(2400 + io.echo_blank_ms * 2),
                )
                .map_err(|_| "V.32 R3/E rate ack timed out".to_string())?;
            telemetry.push_log(format!("Caller: RX {}", r3));

            telemetry.set_handshake_stage("V.32 TRN / B1 Training");
            let trn = gen_broadband_trn(preset, NodeRole::Caller);
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(150);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::ClassicV8V34 => {
            // Phase 1: Wait for Answerer's V.8 ANSam (2100 Hz, 15 Hz AM, 450 ms phase flips).
            telemetry.set_handshake_stage("Wait V.8 ANSam (2100 Hz)");
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_single_tone(b, 2100.0, 0.30)
            })
            .map_err(|_| "No V.8 ANSam (2100 Hz) answer tone detected".to_string())?;
            telemetry.push_log("Caller: Detected V.8 ANSam (2100 Hz, 15 Hz AM)");
            // Wait for Answerer's 1.25 s ANSam + post-TX echo blanking to complete before V.21 CM.
            if !io.sleep_and_drain(1220 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Phase 2: Live ITU-T V.8 CM -> JM over real V.21 300 bps FSK!
            telemetry.set_handshake_stage("V.8 CM/JM (V.21 300 bps)");
            let mut v21_tx = FskModulator::new(FskProfile::for_standard(ModemPreset::V21, false));
            let mut v21_rx = FskDemodulator::new(FskProfile::for_standard(ModemPreset::V21, true));
            let cm = format!("V.8 CM {:?}", preset);

            let mut negotiated = false;
            for attempt in 0..2 {
                if !io.send_ctrl_frame(&mut v21_tx, &cm) {
                    return Err("Aborted".to_string());
                }
                if let Ok(jm) = io.recv_ctrl_frame(
                    &mut v21_rx,
                    "B -> A",
                    Duration::from_millis(4400 + io.echo_blank_ms * 2),
                ) {
                    telemetry.push_log(format!("Caller: RX {}", jm));
                    negotiated = true;
                    break;
                }
                if attempt == 0 {
                    telemetry.push_log("Caller: Retrying V.8 CM (V.21 300 bps)...");
                }
            }
            if !negotiated {
                return Err("V.8 JM negotiation timed out".to_string());
            }

            // Phase 3: ITU-T V.34 Line Probing (Tone B 1200 Hz + L1/L2 21-tone 150 Hz comb "BONG-BONG").
            telemetry.set_handshake_stage("V.34 L1/L2 Line Probe");
            let mut probe_tx = gen_single_tone(1200.0, 0.11, 0.42);
            probe_tx.extend_from_slice(&gen_v34_l1_l2_comb(0.16, 0.34));
            if !io.tx_and_drain(&probe_tx) {
                return Err("Aborted".to_string());
            }

            // Listen for Answerer's Tone A + L1/L2 comb and measure real reverse-path SNR!
            let snr_db = io.wait_for_v34_comb(Duration::from_millis(4500))?;
            telemetry.push_log(format!(
                "Caller: V.34 L1/L2 Probe (B->A) measured SNR = {:.1} dB",
                snr_db
            ));
            telemetry.update_node(false, |n| n.measured_snr_db = Some(snr_db));
            if !io.sleep_and_drain(220) {
                return Err("Aborted".to_string());
            }

            // Phase 4: Broadband RRC equalizer & scrambler training (TRN).
            telemetry.set_handshake_stage("V.34 TRN Equalizer");
            let trn = gen_broadband_trn(preset, NodeRole::Caller);
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(160);

            Ok(HandshakeOutcome {
                measured_snr_db: Some(snr_db),
                measured_fmax_hz: Some(3_400.0),
                negotiated_vx1_tier: None,
                negotiated_vx2_profile: None,
            })
        }

        HandshakeMode::Vx1HyperBand => {
            // Phase 0: Send futuristic X-WAKE triad and wait for X-ANS (2.1 + 6.3 kHz, or 2.1 kHz on PSTN).
            telemetry.set_handshake_stage("V.X1 X-WAKE -> Wait X-ANS");
            let wake = gen_vx1_wake();
            if !io.tx_and_drain(&wake) {
                return Err("Aborted".to_string());
            }
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_dual_tone(b, 2100.0, 6300.0, 0.14)
                    || block_matches_single_tone(b, 2100.0, 0.34)
            })
            .map_err(|_| "No V.X1 X-ANS answer beacon detected".to_string())?;
            telemetry.push_log("Caller: Detected V.X1 X-ANS beacon (2.1+6.3 kHz)");
            if !io.sleep_and_drain(580 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Phase 1 & 2: Transmit 300 Hz -> 20 kHz sonar chirp + 31-tone Schroeder comb probe.
            telemetry.set_handshake_stage("V.X1 X-CHIRP + 31-Tone Probe");
            let mut probe_tx = gen_vx1_chirp(0.32);
            append_silence(&mut probe_tx, 0.04, SAMPLE_RATE as f32);
            probe_tx.extend_from_slice(&gen_vx1_wideband_comb(0.38));
            if !io.tx_and_drain(&probe_tx) {
                return Err("Aborted".to_string());
            }

            // Receive Answerer's reverse-path 31-tone comb probe and analyze 4-subband quality.
            let ba = io.wait_for_vx1_comb(Duration::from_millis(4500))?;
            let ba_tier = ba.recommended_tier();
            telemetry.push_log(format!(
                "Caller: V.X1 Probe (B->A) SNR={:.1}dB [L:{:.0} M:{:.0} U:{:.0} X:{:.0}] fmax={:.1}kHz -> {}",
                ba.overall_snr_db,
                ba.snr_low_db,
                ba.snr_mid_db,
                ba.snr_upper_db,
                ba.snr_ultra_db,
                ba.fmax_hz / 1000.0,
                ba_tier.code()
            ));
            telemetry.update_node(false, |n| {
                n.measured_snr_db = Some(ba.overall_snr_db);
                n.measured_fmax_hz = Some(ba.fmax_hz);
            });
            if !io.sleep_and_drain(240 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Phase 3: Fast 4800 bps QPSK rate lock (`X-NEG`) so even PSTN-filtered lines negotiate cleanly.
            telemetry.set_handshake_stage("V.X1 X-NEG Rate Lock");
            let (mut neg_tx, mut neg_rx) = build_tx_rx_modems(ModemPreset::V32_4800, NodeRole::Caller);
            let req = format!(
                "VX1/1.0 P {:.1} {:.0} {}",
                ba.overall_snr_db,
                ba.fmax_hz,
                ba_tier.code()
            );

            let mut locked_tier: Option<Vx1Tier> = None;
            for attempt in 0..2 {
                if !io.send_ctrl_frame(neg_tx.as_mut(), &req) {
                    return Err("Aborted".to_string());
                }
                if let Ok(reply) =
                    io.recv_ctrl_frame(neg_rx.as_mut(), "B -> A", Duration::from_millis(2200))
                {
                    telemetry.push_log(format!("Caller: RX {}", reply));
                    locked_tier = reply
                        .split_whitespace()
                        .last()
                        .and_then(Vx1Tier::from_code);
                    if locked_tier.is_some() {
                        break;
                    }
                }
                if attempt == 0 {
                    telemetry.push_log("Caller: Retrying V.X1 X-NEG lock frame...");
                }
            }
            let tier = locked_tier.ok_or_else(|| "V.X1 X-NEG rate lock timed out".to_string())?;

            // Phase 4: Wideband RRC equalizer training burst at the negotiated gear tier.
            telemetry.set_handshake_stage(format!("V.X1 X-TRN ({})", tier.label()));
            let trn = gen_broadband_trn_for_session(preset, NodeRole::Caller, Some(tier), None);
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(140);

            Ok(HandshakeOutcome {
                measured_snr_db: Some(ba.overall_snr_db),
                measured_fmax_hz: Some(ba.fmax_hz),
                negotiated_vx1_tier: Some(tier),
                negotiated_vx2_profile: None,
            })
        }

        HandshakeMode::Vx2HyperOfdm => {
            // Phase 0: Send futuristic X2-WAKE 4-note harmonic sequence and detect X2-ANS beacon.
            telemetry.set_handshake_stage("V.X2 X2-WAKE -> Wait X2-ANS");
            let wake = gen_vx2_wake();
            if !io.tx_and_drain(&wake) {
                return Err("Aborted".to_string());
            }
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_dual_tone(b, 2100.0, 8400.0, 0.14)
                    || block_matches_single_tone(b, 2100.0, 0.34)
            })
            .map_err(|_| "No V.X2 X2-ANS answer beacon detected".to_string())?;
            telemetry.push_log("Caller: Detected V.X2 X2-ANS beacon (2.1+8.4 kHz)");
            if !io.sleep_and_drain(540 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Phase 1: Transmit 0.3-20 kHz sonar sweep + 8-symbol 228-tone OFDM wideband sounder.
            telemetry.set_handshake_stage("V.X2 228-Tone OFDM Sounder");
            let mut probe_tx = gen_vx1_chirp(0.24);
            append_silence(&mut probe_tx, 0.04, SAMPLE_RATE as f32);
            probe_tx.extend_from_slice(&gen_vx2_sounder());
            append_silence(&mut probe_tx, 0.04, SAMPLE_RATE as f32);
            if !io.tx_and_drain(&probe_tx) {
                return Err("Aborted".to_string());
            }

            // Measure reverse-path (B->A) 8-subband SNR and bit-loading recommendation.
            let ba = io.wait_for_vx2_sounder(Duration::from_millis(4500))?;
            let ba_prof = ba.recommended_profile();
            telemetry.push_log(format!(
                "Caller: V.X2 Sounder (B->A) SNR={:.1}dB fmax={:.1}kHz -> {} ({})",
                ba.overall_snr_db,
                ba.fmax_hz / 1000.0,
                ba_prof.label(),
                ba_prof.encode_compact()
            ));
            telemetry.update_node(false, |n| {
                n.measured_snr_db = Some(ba.overall_snr_db);
                n.measured_fmax_hz = Some(ba.fmax_hz);
            });
            if !io.sleep_and_drain(180 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Phase 2: Exchange 8-subband bit-loading profile over ultra-robust SB0 QPSK-OFDM + LDPC 3/4.
            telemetry.set_handshake_stage("V.X2 X2-NEG Bit-Loading Lock");
            let ctrl_prof = Vx2Profile::robust_control(false);
            let mut neg_tx = OfdmModulator::new(ctrl_prof);
            let mut neg_rx = OfdmDemodulator::new(ctrl_prof);
            let req = format!("VX2/2.0 P {}", ba_prof.encode_compact());

            let mut locked_prof: Option<Vx2Profile> = None;
            for attempt in 0..2 {
                if !io.send_ctrl_frame(&mut neg_tx, &req) {
                    return Err("Aborted".to_string());
                }
                if let Ok(reply) = io.recv_ctrl_frame(
                    &mut neg_rx,
                    "B -> A",
                    Duration::from_millis(2400 + io.echo_blank_ms * 2),
                ) {
                    telemetry.push_log(format!("Caller: RX {}", reply));
                    locked_prof = reply
                        .split_whitespace()
                        .last()
                        .and_then(Vx2Profile::decode_compact);
                    if locked_prof.is_some() {
                        break;
                    }
                }
                if attempt == 0 {
                    telemetry.push_log("Caller: Retrying V.X2 X2-NEG frame...");
                }
            }
            let profile =
                locked_prof.ok_or_else(|| "V.X2 X2-NEG bit-loading lock timed out".to_string())?;

            // Phase 3: Full-rate OFDM training burst at negotiated bit-loading & LDPC rate.
            telemetry.set_handshake_stage(format!("V.X2 X2-TRN ({})", profile.label()));
            let trn = gen_broadband_trn_for_session(preset, NodeRole::Caller, None, Some(profile));
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(140);

            Ok(HandshakeOutcome {
                measured_snr_db: Some(ba.overall_snr_db),
                measured_fmax_hz: Some(ba.fmax_hz),
                negotiated_vx1_tier: None,
                negotiated_vx2_profile: Some(profile),
            })
        }
    }
}

/// Execute the real **Answerer (Callee)** two-way over-audio handshake state machine.
#[allow(clippy::too_many_arguments)]
pub fn run_answerer_handshake(
    preset: ModemPreset,
    style: HandshakeStyle,
    echo_blank_ms: u64,
    tx: &mut ringbuf::HeapProd<f32>,
    rx: &mut ringbuf::HeapCons<f32>,
    rx_channel_idx: usize,
    is_node_b: bool,
    telemetry: &SharedTelemetry,
    stop: &Arc<AtomicBool>,
    wait_ring_timeout: Duration,
) -> Result<HandshakeOutcome, String> {
    let mode = resolve_handshake_mode(style, preset);
    let mut io = HandshakeIo {
        tx,
        rx,
        rx_channel_idx,
        is_node_b,
        echo_blank_ms,
        telemetry,
        stop,
    };

    // Step 0: Listen on the line for Caller's DTMF dialing tones.
    io.wait_for_blocks(960, 2, wait_ring_timeout, block_matches_dtmf)
        .map_err(|_| "No incoming DTMF call detected".to_string())?;
    telemetry.push_log("Answerer: Incoming DTMF call detected, answering line...");

    // Wait for Caller's remaining DTMF digits to finish (~1.05 s) before ringing back.
    if !io.sleep_and_drain(1050) {
        return Err("Aborted".to_string());
    }
    let ring = gen_ringback();
    if !io.tx_and_drain(&ring) {
        return Err("Aborted".to_string());
    }

    match mode {
        HandshakeMode::LegacyFsk => {
            let ans_freq = if preset == ModemPreset::Bell103 {
                2225.0
            } else {
                2100.0
            };
            let ans = gen_single_tone(ans_freq, 0.85, 0.44);
            if !io.tx_and_drain(&ans) {
                return Err("Aborted".to_string());
            }

            let mut fsk_rx = FskDemodulator::new(FskProfile::for_standard(preset, false));
            let mut fsk_tx = FskModulator::new(FskProfile::for_standard(preset, true));
            let cm = io
                .recv_ctrl_frame(
                    &mut fsk_rx,
                    "A -> B",
                    Duration::from_millis(5200 + io.echo_blank_ms * 2),
                )
                .map_err(|_| "Timed out waiting for Caller FSK CM".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", cm));

            let jm = format!("V.8 JM {:?}", preset);
            if !io.send_ctrl_frame(&mut fsk_tx, &jm) {
                return Err("Aborted".to_string());
            }
            let _ = io.sleep_and_drain(120);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::V22bis => {
            // V.25 2100 Hz ANS -> 75 ms silence -> USB1 (2400 + 1800 Hz guard tone).
            let mut ans_usb1 = gen_ansam(0.80, false, false);
            append_silence(&mut ans_usb1, 0.075, SAMPLE_RATE as f32);
            ans_usb1.extend_from_slice(&gen_v22bis_usb1(0.58));
            if !io.tx_and_drain(&ans_usb1) {
                return Err("Aborted".to_string());
            }

            let (mut tx_m, mut rx_m) = build_tx_rx_modems(ModemPreset::V22, NodeRole::Answerer);
            let cm = io
                .recv_ctrl_frame(
                    rx_m.as_mut(),
                    "A -> B",
                    Duration::from_millis(4200 + io.echo_blank_ms * 2),
                )
                .map_err(|_| "Timed out waiting for Caller V.22bis S1/CM".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", cm));

            let s1 = gen_v22bis_s1(0.14, true);
            if !io.tx_and_drain(&s1) {
                return Err("Aborted".to_string());
            }
            let jm = format!("V.22bis S1/JM [{}]", preset.label());
            if !io.send_ctrl_frame(tx_m.as_mut(), &jm) {
                return Err("Aborted".to_string());
            }

            let sb1 = gen_broadband_trn(preset, NodeRole::Answerer);
            let _ = io.tx_and_drain(&sb1);
            let _ = io.sleep_and_drain(150);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::V32 => {
            // V.25 2100 Hz ANS with 450 ms phase reversals.
            let ans = gen_ansam(0.90, false, true);
            if !io.tx_and_drain(&ans) {
                return Err("Aborted".to_string());
            }

            // Detect Caller's AA (1800 Hz), reply with classic AC (600 + 3000 Hz dual-tone).
            io.wait_for_blocks(
                960,
                3,
                Duration::from_millis(4200 + io.echo_blank_ms * 2),
                |b| block_matches_single_tone(b, 1800.0, 0.35),
            )
            .map_err(|_| "No V.32 AA (1800 Hz) detected from Caller".to_string())?;
            telemetry.push_log("Answerer: Detected V.32 AA (1800 Hz), sending AC (600+3000 Hz)");
            // In echo-blanked mono mode, wait for Caller's remaining 480 ms AA + echo blank tail before sending AC.
            if io.echo_blank_ms > 0 && !io.sleep_and_drain(440 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            let ac = gen_dual_tone(600.0, 3000.0, 0.55, 0.44);
            if !io.tx_and_drain(&ac) {
                return Err("Aborted".to_string());
            }

            let (mut tx_m, mut rx_m) = build_tx_rx_modems(ModemPreset::V32_4800, NodeRole::Answerer);
            let r1 = io
                .recv_ctrl_frame(
                    rx_m.as_mut(),
                    "A -> B",
                    Duration::from_millis(4000 + io.echo_blank_ms * 2),
                )
                .map_err(|_| "Timed out waiting for V.32 R1/R2".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", r1));

            let r3 = format!("V.32 R3/E [{}]", preset.label());
            if !io.send_ctrl_frame(tx_m.as_mut(), &r3) {
                return Err("Aborted".to_string());
            }

            let trn = gen_broadband_trn(preset, NodeRole::Answerer);
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(150);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::ClassicV8V34 => {
            // Phase 1: Transmit V.8 ANSam (2100 Hz, 15 Hz AM, 450 ms 180° phase flips, 1.25 s).
            telemetry.push_log("Answerer: TX V.8 ANSam (2100 Hz, 15 Hz AM, 450 ms flips)");
            let ansam = gen_ansam(1.25, true, true);
            if !io.tx_and_drain(&ansam) {
                return Err("Aborted".to_string());
            }

            // Phase 2: Demodulate Caller's real V.8 CM (V.21 300 bps low band) and reply with JM!
            let mut v21_rx = FskDemodulator::new(FskProfile::for_standard(ModemPreset::V21, false));
            let mut v21_tx = FskModulator::new(FskProfile::for_standard(ModemPreset::V21, true));
            let cm = io
                .recv_ctrl_frame(
                    &mut v21_rx,
                    "A -> B",
                    Duration::from_millis(5500 + io.echo_blank_ms * 2),
                )
                .map_err(|_| "Timed out waiting for V.8 CM (V.21 300 bps)".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", cm));

            let jm = format!("V.8 JM {:?}", preset);
            if !io.send_ctrl_frame(&mut v21_tx, &jm) {
                return Err("Aborted".to_string());
            }

            // Phase 3: Measure Caller's V.34 L1/L2 21-tone comb SNR, then transmit Tone A + L1/L2 back!
            let snr_db = io.wait_for_v34_comb(Duration::from_millis(4500))?;
            telemetry.push_log(format!(
                "Answerer: V.34 L1/L2 Probe (A->B) measured SNR = {:.1} dB",
                snr_db
            ));
            telemetry.update_node(is_node_b, |n| n.measured_snr_db = Some(snr_db));
            if !io.sleep_and_drain(180) {
                return Err("Aborted".to_string());
            }

            let mut probe_tx = gen_single_tone(2400.0, 0.11, 0.42);
            probe_tx.extend_from_slice(&gen_v34_l1_l2_comb(0.16, 0.34));
            if !io.tx_and_drain(&probe_tx) {
                return Err("Aborted".to_string());
            }

            // Phase 4: Broadband RRC equalizer & scrambler training (TRN).
            let trn = gen_broadband_trn(preset, NodeRole::Answerer);
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(160);

            Ok(HandshakeOutcome {
                measured_snr_db: Some(snr_db),
                measured_fmax_hz: Some(3_400.0),
                negotiated_vx1_tier: None,
                negotiated_vx2_profile: None,
            })
        }

        HandshakeMode::Vx1HyperBand => {
            // Phase 0: Send V.X1 dual-harmonic X-ANS beacon (2100 + 6300 Hz shimmer).
            telemetry.push_log("Answerer: TX V.X1 X-ANS beacon (2.1 + 6.3 kHz)");
            let beacon = gen_vx1_answer_beacon(0.62);
            if !io.tx_and_drain(&beacon) {
                return Err("Aborted".to_string());
            }

            // Phase 1 & 2: Receive Caller's X-CHIRP + 31-tone Schroeder comb and measure A->B quality.
            let ab = io.wait_for_vx1_comb(Duration::from_millis(4500))?;
            let ab_tier = ab.recommended_tier();
            telemetry.push_log(format!(
                "Answerer: V.X1 Probe (A->B) SNR={:.1}dB [L:{:.0} M:{:.0} U:{:.0} X:{:.0}] fmax={:.1}kHz -> {}",
                ab.overall_snr_db,
                ab.snr_low_db,
                ab.snr_mid_db,
                ab.snr_upper_db,
                ab.snr_ultra_db,
                ab.fmax_hz / 1000.0,
                ab_tier.code()
            ));
            telemetry.update_node(is_node_b, |n| {
                n.measured_snr_db = Some(ab.overall_snr_db);
                n.measured_fmax_hz = Some(ab.fmax_hz);
            });
            if !io.sleep_and_drain(180) {
                return Err("Aborted".to_string());
            }

            // Transmit Answerer's reverse-path 31-tone comb probe (B->A).
            let mut probe_tx = gen_vx1_chirp(0.18);
            append_silence(&mut probe_tx, 0.03, SAMPLE_RATE as f32);
            probe_tx.extend_from_slice(&gen_vx1_wideband_comb(0.38));
            if !io.tx_and_drain(&probe_tx) {
                return Err("Aborted".to_string());
            }

            // Phase 3: Receive Caller's X-NEG probe summary over 4800 bps QPSK and lock mutual tier.
            let (mut neg_tx, mut neg_rx) =
                build_tx_rx_modems(ModemPreset::V32_4800, NodeRole::Answerer);
            let req = io
                .recv_ctrl_frame(neg_rx.as_mut(), "A -> B", Duration::from_secs(4))
                .map_err(|_| "Timed out waiting for Caller V.X1 X-NEG frame".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", req));

            let peer_tier = req
                .split_whitespace()
                .last()
                .and_then(Vx1Tier::from_code)
                .unwrap_or(ab_tier);
            let final_tier = ab_tier.min(peer_tier);

            let lock_msg = format!("VX1/1.0 L {}", final_tier.code());
            if io.echo_blank_ms > 0 && !io.sleep_and_drain(io.echo_blank_ms + 40) {
                return Err("Aborted".to_string());
            }
            if !io.send_ctrl_frame(neg_tx.as_mut(), &lock_msg) {
                return Err("Aborted".to_string());
            }
            telemetry.push_log(format!(
                "Answerer: V.X1 Rate Locked -> {} ({} bps)",
                final_tier.label(),
                final_tier.bitrate_bps()
            ));

            // Phase 4: Wideband RRC equalizer training burst at the negotiated gear tier.
            let trn =
                gen_broadband_trn_for_session(preset, NodeRole::Answerer, Some(final_tier), None);
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(140);

            Ok(HandshakeOutcome {
                measured_snr_db: Some(ab.overall_snr_db),
                measured_fmax_hz: Some(ab.fmax_hz),
                negotiated_vx1_tier: Some(final_tier),
                negotiated_vx2_profile: None,
            })
        }

        HandshakeMode::Vx2HyperOfdm => {
            // Phase 0: Send V.X2 dual-harmonic X2-ANS beacon (2100 + 8400 Hz shimmer).
            telemetry.push_log("Answerer: TX V.X2 X2-ANS beacon (2.1 + 8.4 kHz)");
            let beacon = gen_vx2_answer_beacon(0.58);
            if !io.tx_and_drain(&beacon) {
                return Err("Aborted".to_string());
            }

            // Phase 1: Receive Caller's 228-tone OFDM wideband sounder and measure A->B 8-subband SNR.
            let ab = io.wait_for_vx2_sounder(Duration::from_millis(4500))?;
            let ab_prof = ab.recommended_profile();
            telemetry.push_log(format!(
                "Answerer: V.X2 Sounder (A->B) SNR={:.1}dB fmax={:.1}kHz -> {} ({})",
                ab.overall_snr_db,
                ab.fmax_hz / 1000.0,
                ab_prof.label(),
                ab_prof.encode_compact()
            ));
            telemetry.update_node(is_node_b, |n| {
                n.measured_snr_db = Some(ab.overall_snr_db);
                n.measured_fmax_hz = Some(ab.fmax_hz);
            });
            if !io.sleep_and_drain(160 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Transmit Answerer's reverse-path 228-tone OFDM wideband sounder (B->A).
            let mut probe_tx = gen_vx1_chirp(0.16);
            append_silence(&mut probe_tx, 0.03, SAMPLE_RATE as f32);
            probe_tx.extend_from_slice(&gen_vx2_sounder());
            append_silence(&mut probe_tx, 0.04, SAMPLE_RATE as f32);
            if !io.tx_and_drain(&probe_tx) {
                return Err("Aborted".to_string());
            }

            // Phase 2: Negotiate symmetric per-subband bit-loading over robust SB0 QPSK-OFDM + LDPC 3/4.
            let ctrl_prof = Vx2Profile::robust_control(false);
            let mut neg_tx = OfdmModulator::new(ctrl_prof);
            let mut neg_rx = OfdmDemodulator::new(ctrl_prof);
            let req = io
                .recv_ctrl_frame(&mut neg_rx, "A -> B", Duration::from_secs(4))
                .map_err(|_| "Timed out waiting for Caller V.X2 X2-NEG frame".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", req));

            let peer_prof = req
                .split_whitespace()
                .last()
                .and_then(Vx2Profile::decode_compact)
                .unwrap_or(ab_prof);
            let final_prof = ab_prof.intersect(peer_prof);

            let lock_msg = format!("VX2/2.0 L {}", final_prof.encode_compact());
            if io.echo_blank_ms > 0 && !io.sleep_and_drain(io.echo_blank_ms + 40) {
                return Err("Aborted".to_string());
            }
            if !io.send_ctrl_frame(&mut neg_tx, &lock_msg) {
                return Err("Aborted".to_string());
            }
            telemetry.push_log(format!(
                "Answerer: V.X2 Bit-Loading Locked -> {} (net {} bps / raw {} bps | CP={})",
                final_prof.label(),
                final_prof.net_bitrate_bps(),
                final_prof.raw_bitrate_bps(),
                final_prof.cp_len
            ));

            // Phase 3: Full-rate OFDM training burst at negotiated bit-loading & LDPC rate.
            let trn =
                gen_broadband_trn_for_session(preset, NodeRole::Answerer, None, Some(final_prof));
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(140);

            Ok(HandshakeOutcome {
                measured_snr_db: Some(ab.overall_snr_db),
                measured_fmax_hz: Some(ab.fmax_hz),
                negotiated_vx1_tier: None,
                negotiated_vx2_profile: Some(final_prof),
            })
        }
    }
}

fn append_dual_tone(out: &mut Vec<f32>, f1: f32, f2: f32, secs: f32, amp: f32, sr: f32) {
    let count = (secs * sr) as usize;
    let ramp = (0.004 * sr) as usize;
    for i in 0..count {
        let env = edge_envelope(i, count, ramp);
        let s =
            ((TAU * f1 * i as f32 / sr).sin() + (TAU * f2 * i as f32 / sr).sin()) * 0.5 * amp * env;
        out.push(s);
    }
}

fn append_silence(out: &mut Vec<f32>, secs: f32, sr: f32) {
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
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    fn add_awgn(samples: &mut [f32], snr_db: f32, seed: u64) {
        let sig_pow: f32 = samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32;
        let sigma = (sig_pow / 10.0f32.powf(snr_db / 10.0)).sqrt();
        let mut rng = StdRng::seed_from_u64(seed);
        for s in samples.iter_mut() {
            let u1 = rng.gen::<f32>().clamp(1e-7, 1.0);
            let u2 = rng.gen::<f32>();
            let z = (-2.0 * u1.ln()).sqrt() * (std::f32::consts::TAU * u2).cos();
            *s += z * sigma;
        }
    }

    #[test]
    fn v34_comb_snr_estimator_accuracy() {
        // Test clean comb -> high SNR (>45 dB).
        let clean = gen_v34_l1_l2_comb(0.16, 0.34);
        let clean_snr = analyze_v34_comb_block(&clean[4800..4800 + 1920])
            .expect("clean V.34 comb should be detected");
        assert!(clean_snr > 45.0, "clean comb SNR too low: {:.1}", clean_snr);

        // Test 24 dB AWGN -> estimated SNR within ±3.5 dB of 24 dB.
        let mut noisy = clean.clone();
        add_awgn(&mut noisy, 24.0, 34);
        let mut readings = Vec::new();
        for start in (1920..noisy.len() - 1920).step_by(1920) {
            if let Some(s) = analyze_v34_comb_block(&noisy[start..start + 1920]) {
                readings.push(s);
            }
        }
        assert!(readings.len() >= 5, "should detect noisy comb blocks");
        let avg = readings.iter().sum::<f32>() / readings.len() as f32;
        assert!(
            (avg - 24.0).abs() < 3.5,
            "expected ~24 dB SNR, measured {:.1} dB",
            avg
        );
    }

    #[test]
    fn goertzel_detectors_ansam_v32_ac_and_dtmf() {
        let mut ansam = gen_ansam(0.5, true, true);
        add_awgn(&mut ansam, 15.0, 2100);
        assert!(block_matches_single_tone(&ansam[960..1920], 2100.0, 0.30));
        assert!(!block_matches_single_tone(&ansam[960..1920], 1200.0, 0.30));

        let mut ac = gen_dual_tone(600.0, 3000.0, 0.3, 0.44);
        add_awgn(&mut ac, 15.0, 32);
        assert!(block_matches_dual_tone(&ac[960..1920], 600.0, 3000.0, 0.16));

        let dtmf = gen_dial_tone_and_dtmf(DIAL_NUMBER);
        // First digit starts after 280 ms dial tone + 60 ms silence = 340 ms (~16320 samples).
        assert!(block_matches_dtmf(&dtmf[17000..17960]));
        // Pure white noise must NOT false-trigger ANSam or DTMF.
        let mut noise = vec![0.2f32; 1920];
        add_awgn(&mut noise, -20.0, 999);
        assert!(!block_matches_single_tone(&noise[..960], 2100.0, 0.30));
        assert!(!block_matches_dtmf(&noise[..960]));
    }

    #[test]
    fn vx1_comb_probe_detects_snr_and_band_cutoff() {
        use crate::dsp::rrc::PstnLineFilter;

        let clean = gen_vx1_wideband_comb(0.36);
        let clean_res = analyze_vx1_comb_samples(&clean[960..clean.len() - 960])
            .expect("clean V.X1 comb should be detected");
        assert!(
            clean_res.overall_snr_db > 40.0,
            "clean comb SNR too low: {:.1}",
            clean_res.overall_snr_db
        );
        assert!(clean_res.fmax_hz >= 19_000.0);
        assert_eq!(clean_res.recommended_tier(), Vx1Tier::T4Turbo80k);

        // 28 dB AWGN -> still locks T4Turbo80k.
        let mut snr28 = clean.clone();
        add_awgn(&mut snr28, 28.0, 1028);
        let res28 = analyze_vx1_comb_samples(&snr28[960..snr28.len() - 960])
            .expect("28 dB comb should be detected");
        assert!(
            (res28.overall_snr_db - 28.0).abs() < 3.0,
            "expected ~28 dB, got {:.1}",
            res28.overall_snr_db
        );
        assert_eq!(res28.recommended_tier(), Vx1Tier::T4Turbo80k);

        // 19 dB AWGN -> steps down to T2Wide32k (16-QAM).
        let mut snr19 = clean.clone();
        add_awgn(&mut snr19, 19.0, 1019);
        let res19 = analyze_vx1_comb_samples(&snr19[960..snr19.len() - 960])
            .expect("19 dB comb should be detected");
        assert!(
            (res19.overall_snr_db - 19.0).abs() < 3.0,
            "expected ~19 dB, got {:.1}",
            res19.overall_snr_db
        );
        assert_eq!(res19.recommended_tier(), Vx1Tier::T2Wide32k);

        // 13 dB AWGN -> steps down to T1Robust16k (QPSK).
        let mut snr13 = clean.clone();
        add_awgn(&mut snr13, 13.0, 1013);
        let res13 = analyze_vx1_comb_samples(&snr13[960..snr13.len() - 960])
            .expect("13 dB comb should be detected");
        assert_eq!(res13.recommended_tier(), Vx1Tier::T1Robust16k);

        // PSTN 300-3400 Hz voiceband filter -> detects steep cutoff and selects VbPstn4800.
        let mut pstn = PstnLineFilter::new(SAMPLE_RATE);
        let filtered: Vec<f32> = clean.iter().map(|&s| pstn.process(s)).collect();
        let res_pstn = analyze_vx1_comb_samples(&filtered[1920..filtered.len() - 960])
            .expect("PSTN-filtered comb should still be detected via low band");
        assert!(
            res_pstn.fmax_hz <= 4_000.0,
            "PSTN fmax should be <=4kHz, got {:.0}",
            res_pstn.fmax_hz
        );
        assert_eq!(res_pstn.recommended_tier(), Vx1Tier::VbPstn4800);
    }
}
