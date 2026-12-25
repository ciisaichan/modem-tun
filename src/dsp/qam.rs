//! Authentic single-carrier passband QAM & DPSK modem engine implementing:
//! - ITU-T V.22 (1200 bps, 600 Bd, 4-DPSK, 1200/2400 Hz, RRC alpha=0.75)
//! - ITU-T V.22bis (2400 bps, 600 Bd, 16-QAM, 1200/2400 Hz, RRC alpha=0.75)
//! - ITU-T V.32 (4800 bps, 2400 Bd, QPSK, 1800 Hz, RRC alpha=0.25)
//! - ITU-T V.29 (9600 bps, 2400 Bd, 16-Star QAM, 1700 Hz, RRC alpha=0.25)
//! - ITU-T V.32 (9600 bps, 2400 Bd, 16-QAM, 1800 Hz, RRC alpha=0.25)
//!
//! Features official ITU-T differential phase/amplitude mapping tables, self-synchronizing
//! scramblers, RRC pulse shaping & matched filtering, complex sync correlation for exact
//! timing/phase/AGC lock, 2nd-order decision-directed Costas PLL, and Gardner fractional
//! timing recovery—emitting true equalized baseband `(I, Q)` points to the Constellation Diagram.

use std::f64::consts::TAU;

use crate::config::{ModemPreset, Vx1Tier};
use crate::dsp::framing::{decode_body, encode_frame, parse_header, FrameHeader, CRC32_LEN, HEADER_LEN};
use crate::dsp::modem::{DecodedFrame, DemodOutput, ModemDemodulator, ModemModulator};
use crate::dsp::rrc::design_rrc;
use crate::dsp::scrambler::ScramblerKind;
use crate::dsp::SAMPLE_RATE;
use crate::telemetry::ConstellationPoint;

const CLOCK_WAKE_SYMS: usize = 16;

/// 16-symbol high-autocorrelation complex sync sequence on the diagonal ring (`±0.7071 ± 0.7071j`).
/// Peak autocorrelation = 16.0; resolves exact frame boundary, 360° carrier phase, and AGC gain.
const SYNC_SIGNS: [f32; 16] = [
    1.0, 1.0, 1.0, 1.0, -1.0, 1.0, -1.0, 1.0, 1.0, -1.0, -1.0, 1.0, -1.0, -1.0, -1.0, 1.0,
];

const INV_SQRT2: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// Constellation & differential encoding family.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum QamScheme {
    /// ITU-T V.22 / V.32-4800: 4-point differential QPSK (`(±1, ±1)` normalized).
    Dpsk4,
    /// ITU-T V.22bis / V.32-9600: 16-point 4x4 square QAM (`{±1, ±3} x {±1, ±3}`) with quadrant diff-phase.
    Square16,
    /// ITU-T V.29-9600: 16-point 3-ring star QAM (8 phases x 4 amplitude levels).
    V29Star16,
    /// V.X1 HyperBand v1.0: 32-point cross QAM (`{±1, ±3, ±5}^2 \ {(±5, ±5)}`, 5 bits/sym, quadrant diff-phase).
    Cross32,
}

/// Complete physical-layer specification for one passband QAM/DPSK direction.
#[derive(Clone, Debug)]
pub struct QamProfile {
    pub preset: ModemPreset,
    pub scheme: QamScheme,
    pub scrambler: ScramblerKind,
    pub sample_rate: u32,
    pub samples_per_symbol: usize,
    pub bits_per_symbol: usize,
    pub carrier_hz: f32,
    pub rrc_alpha: f64,
    pub rrc_half_span: usize,
}

impl QamProfile {
    pub fn for_standard(preset: ModemPreset, use_high_band: bool) -> Self {
        match preset {
            ModemPreset::V22 => Self {
                preset,
                scheme: QamScheme::Dpsk4,
                scrambler: ScramblerKind::ItuV22,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 600) as usize, // 80
                bits_per_symbol: 2,
                carrier_hz: if use_high_band { 2400.0 } else { 1200.0 },
                rrc_alpha: 0.75,
                rrc_half_span: 3,
            },
            ModemPreset::V22bis => Self {
                preset,
                scheme: QamScheme::Square16,
                scrambler: ScramblerKind::ItuV22,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 600) as usize, // 80
                bits_per_symbol: 4,
                carrier_hz: if use_high_band { 2400.0 } else { 1200.0 },
                rrc_alpha: 0.75,
                rrc_half_span: 3,
            },
            ModemPreset::V32_4800 => Self {
                preset,
                scheme: QamScheme::Dpsk4,
                scrambler: ScramblerKind::ItuV29V32,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 2400) as usize, // 20
                bits_per_symbol: 2,
                carrier_hz: 1800.0,
                rrc_alpha: 0.15,
                rrc_half_span: 8,
            },
            ModemPreset::V29_9600 => Self {
                preset,
                scheme: QamScheme::V29Star16,
                scrambler: ScramblerKind::ItuV29V32,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 2400) as usize, // 20
                bits_per_symbol: 4,
                carrier_hz: 1700.0,
                rrc_alpha: 0.15,
                rrc_half_span: 8,
            },
            ModemPreset::Vx1HyperBand => Self::for_vx1_tier(Vx1Tier::T4Turbo80k),
            _ => Self {
                preset: ModemPreset::V32_9600,
                scheme: QamScheme::Square16,
                scrambler: ScramblerKind::ItuV29V32,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 2400) as usize, // 20
                bits_per_symbol: 4,
                carrier_hz: 1800.0,
                rrc_alpha: 0.15,
                rrc_half_span: 8,
            },
        }
    }

    /// Build the exact `V.X1 HyperBand v1.0` physical-layer profile for a negotiated gear tier.
    pub fn for_vx1_tier(tier: Vx1Tier) -> Self {
        match tier {
            // 16,000 Bd x 5 b/sym = 80,000 bps; RF band 1,400..19,800 Hz (fits 44.1 kHz audio passband).
            Vx1Tier::T4Turbo80k => Self {
                preset: ModemPreset::Vx1HyperBand,
                scheme: QamScheme::Cross32,
                scrambler: ScramblerKind::ItuV29V32,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 16_000) as usize, // 3
                bits_per_symbol: 5,
                carrier_hz: 10_600.0,
                rrc_alpha: 0.15,
                rrc_half_span: 12,
            },
            // 12,000 Bd x 5 b/sym = 60,000 bps; RF band 2,700..16,500 Hz.
            Vx1Tier::T3HiFi60k => Self {
                preset: ModemPreset::Vx1HyperBand,
                scheme: QamScheme::Cross32,
                scrambler: ScramblerKind::ItuV29V32,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 12_000) as usize, // 4
                bits_per_symbol: 5,
                carrier_hz: 9_600.0,
                rrc_alpha: 0.15,
                rrc_half_span: 10,
            },
            // 8,000 Bd x 4 b/sym = 32,000 bps; RF band 1,800..11,000 Hz.
            Vx1Tier::T2Wide32k => Self {
                preset: ModemPreset::Vx1HyperBand,
                scheme: QamScheme::Square16,
                scrambler: ScramblerKind::ItuV29V32,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 8_000) as usize, // 6
                bits_per_symbol: 4,
                carrier_hz: 6_400.0,
                rrc_alpha: 0.15,
                rrc_half_span: 9,
            },
            // 8,000 Bd x 2 b/sym = 16,000 bps; RF band 1,800..11,000 Hz.
            Vx1Tier::T1Robust16k => Self {
                preset: ModemPreset::Vx1HyperBand,
                scheme: QamScheme::Dpsk4,
                scrambler: ScramblerKind::ItuV29V32,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 8_000) as usize, // 6
                bits_per_symbol: 2,
                carrier_hz: 6_400.0,
                rrc_alpha: 0.15,
                rrc_half_span: 9,
            },
            // 2,400 Bd x 2 b/sym = 4,800 bps; PSTN voiceband fallback 420..3,180 Hz.
            Vx1Tier::VbPstn4800 => Self {
                preset: ModemPreset::Vx1HyperBand,
                scheme: QamScheme::Dpsk4,
                scrambler: ScramblerKind::ItuV29V32,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 2_400) as usize, // 20
                bits_per_symbol: 2,
                carrier_hz: 1_800.0,
                rrc_alpha: 0.15,
                rrc_half_span: 8,
            },
        }
    }

    /// Ideal constellation points scaled by `0.86` for crisp rendering inside the circular GUI graticule.
    pub fn ideal_constellation_targets(&self) -> Vec<(f32, f32, &'static str)> {
        const UI_SCALE: f32 = 0.86;
        match self.scheme {
            QamScheme::Dpsk4 => vec![
                (INV_SQRT2 * UI_SCALE, INV_SQRT2 * UI_SCALE, "Q1"),
                (-INV_SQRT2 * UI_SCALE, INV_SQRT2 * UI_SCALE, "Q2"),
                (-INV_SQRT2 * UI_SCALE, -INV_SQRT2 * UI_SCALE, "Q3"),
                (INV_SQRT2 * UI_SCALE, -INV_SQRT2 * UI_SCALE, "Q4"),
            ],
            QamScheme::Square16 => {
                let norm = 18.0f32.sqrt();
                let mut pts = Vec::with_capacity(16);
                for q in 0..4u8 {
                    for sub in 0..4u8 {
                        let (i, qv) = square16_point(q, sub);
                        let lbl = if sub == 3 {
                            match q {
                                0 => "Q1",
                                1 => "Q2",
                                2 => "Q3",
                                _ => "Q4",
                            }
                        } else {
                            ""
                        };
                        pts.push((i * UI_SCALE * (norm / norm), qv * UI_SCALE, lbl));
                    }
                }
                pts
            }
            QamScheme::V29Star16 => {
                let mut pts = Vec::with_capacity(16);
                for p in 0..8u8 {
                    for amp_bit in 0..2u8 {
                        let (i, qv) = v29_point(p, amp_bit);
                        let lbl = match (p, amp_bit) {
                            (0, 1) => "0",
                            (2, 1) => "90",
                            (4, 1) => "180",
                            (6, 1) => "270",
                            _ => "",
                        };
                        pts.push((i * UI_SCALE, qv * UI_SCALE, lbl));
                    }
                }
                pts
            }
            QamScheme::Cross32 => {
                let mut pts = Vec::with_capacity(32);
                for q in 0..4u8 {
                    for sub in 0..8u8 {
                        let (i, qv) = cross32_point(q, sub);
                        let lbl = if sub == 0b101 {
                            match q {
                                0 => "Q1",
                                1 => "Q2",
                                2 => "Q3",
                                _ => "Q4",
                            }
                        } else {
                            ""
                        };
                        pts.push((i * UI_SCALE, qv * UI_SCALE, lbl));
                    }
                }
                pts
            }
        }
    }
}

// ============================================================================
// Exact ITU-T Differential Phase & Constellation Coordinate Tables
// ============================================================================

/// Table 1/V.22 & V.22bis: 2-bit dibit -> quadrant phase shift (`0..=3` in `+90°` steps).
#[inline]
fn v22_dibit_to_delta_q(dibit: u8) -> u8 {
    match dibit & 0b11 {
        0b00 => 1, // +90°
        0b01 => 0, //   0°
        0b11 => 3, // +270° (-90°)
        0b10 => 2, // +180°
        _ => 0,
    }
}

#[inline]
fn v22_delta_q_to_dibit(dq: u8) -> u8 {
    match dq & 0b11 {
        1 => 0b00,
        0 => 0b01,
        3 => 0b11,
        2 => 0b10,
        _ => 0b01,
    }
}

/// Rotate Quadrant-0 base coordinates `(x, y)` counterclockwise by `q * 90°`.
#[inline]
fn rotate_quadrant(x: f32, y: f32, q: u8) -> (f32, f32) {
    match q & 0b11 {
        0 => (x, y),
        1 => (-y, x),
        2 => (-x, -y),
        _ => (y, -x),
    }
}

/// Normalized 4-point DPSK coordinate for quadrant `q` (`0..=3`), unit radius `1.0`.
#[inline]
fn dpsk4_point(q: u8) -> (f32, f32) {
    rotate_quadrant(INV_SQRT2, INV_SQRT2, q)
}

/// Normalized 16-point `{±1, ±3} x {±1, ±3}` Square QAM coordinate (`max radius = 1.0`).
#[inline]
fn square16_point(q: u8, sub_bits: u8) -> (f32, f32) {
    let inv_max = 1.0 / 18.0f32.sqrt();
    let (bx, by) = match sub_bits & 0b11 {
        0b00 => (1.0, 1.0),
        0b01 => (3.0, 1.0),
        0b10 => (1.0, 3.0),
        _ => (3.0, 3.0),
    };
    let (rx, ry) = rotate_quadrant(bx, by, q);
    (rx * inv_max, ry * inv_max)
}

/// Table 1/V.29: 3-bit `(Q2, Q3, Q4)` -> differential phase change in `+45°` steps (`0..=7`).
#[inline]
fn v29_tribit_to_delta_p(tribit: u8) -> u8 {
    match tribit & 0b111 {
        0b001 => 0, //   0°
        0b000 => 1, //  45°
        0b010 => 2, //  90°
        0b011 => 3, // 135°
        0b111 => 4, // 180°
        0b110 => 5, // 225°
        0b100 => 6, // 270°
        0b101 => 7, // 315°
        _ => 0,
    }
}

#[inline]
fn v29_delta_p_to_tribit(dp: u8) -> u8 {
    match dp & 0b111 {
        0 => 0b001,
        1 => 0b000,
        2 => 0b010,
        3 => 0b011,
        4 => 0b111,
        5 => 0b110,
        6 => 0b100,
        7 => 0b101,
        _ => 0b001,
    }
}

/// Normalized ITU-T V.29 3-ring 16-point star coordinate (`max radius = 1.0`, raw max = `5.0`).
#[inline]
fn v29_point(phase_idx: u8, q1_amp_bit: u8) -> (f32, f32) {
    let inv_max = 1.0 / 5.0;
    let p = phase_idx & 0b111;
    let (x, y) = match (p, q1_amp_bit & 1) {
        // Axes (0°, 90°, 180°, 270°): Q1=0 -> ±3, Q1=1 -> ±5
        (0, 0) => (3.0, 0.0),
        (0, 1) => (5.0, 0.0),
        (2, 0) => (0.0, 3.0),
        (2, 1) => (0.0, 5.0),
        (4, 0) => (-3.0, 0.0),
        (4, 1) => (-5.0, 0.0),
        (6, 0) => (0.0, -3.0),
        (6, 1) => (0.0, -5.0),
        // Diagonals (45°, 135°, 225°, 315°): Q1=0 -> (±1, ±1), Q1=1 -> (±3, ±3)
        (1, 0) => (1.0, 1.0),
        (1, 1) => (3.0, 3.0),
        (3, 0) => (-1.0, 1.0),
        (3, 1) => (-3.0, 3.0),
        (5, 0) => (-1.0, -1.0),
        (5, 1) => (-3.0, -3.0),
        (7, 0) => (1.0, -1.0),
        (_, _) => (3.0, -3.0),
    };
    (x * inv_max, y * inv_max)
}

/// Normalized 32-point Cross QAM (`{±1, ±3, ±5}^2 \ {(±5, ±5)}`, 8 points per quadrant, max radius = `1.0`).
#[inline]
fn cross32_point(q: u8, sub_bits: u8) -> (f32, f32) {
    let inv_max = 1.0 / 34.0f32.sqrt();
    let (bx, by) = match sub_bits & 0b111 {
        0b000 => (1.0, 1.0),
        0b001 => (3.0, 1.0),
        0b010 => (1.0, 3.0),
        0b011 => (3.0, 3.0),
        0b100 => (5.0, 1.0),
        0b101 => (5.0, 3.0),
        0b110 => (1.0, 5.0),
        _ => (3.0, 5.0),
    };
    let (rx, ry) = rotate_quadrant(bx, by, q);
    (rx * inv_max, ry * inv_max)
}

/// Passband RRC-shaped QAM/DPSK burst modulator.
pub struct QamModulator {
    profile: QamProfile,
    rrc: Vec<f32>,
    carrier_phase: f64,
}

impl QamModulator {
    pub fn new(profile: QamProfile) -> Self {
        let rrc = design_rrc(
            profile.samples_per_symbol,
            profile.rrc_alpha,
            profile.rrc_half_span,
        );
        Self {
            profile,
            rrc,
            carrier_phase: 0.0,
        }
    }
}

impl ModemModulator for QamModulator {
    fn modulate_frame(&mut self, flags: u8, payload: &[u8]) -> Vec<f32> {
        let frame_bytes = encode_frame(flags, payload, self.profile.scrambler);
        let bps = self.profile.bits_per_symbol;
        let data_syms = (frame_bytes.len() * 8).div_ceil(bps);

        // Use at least `rrc_half_span + 2` zero guard symbols on both ends so 100% of every
        // symbol's RRC impulse response (especially the trailing CRC-32 bytes) stays intact.
        let guard_syms = self.profile.rrc_half_span + 2;

        let mut syms: Vec<(f32, f32)> = Vec::with_capacity(
            guard_syms * 2 + CLOCK_WAKE_SYMS + SYNC_SIGNS.len() + EQ_TRAIN_SYMS.len() + data_syms,
        );

        // Leading zero guard symbols so RRC filter starts cleanly from 0.
        syms.extend(std::iter::repeat_n((0.0, 0.0), guard_syms));

        // 16 alternating diagonal clock wakeup symbols.
        for i in 0..CLOCK_WAKE_SYMS {
            let s = if i.is_multiple_of(2) { INV_SQRT2 } else { -INV_SQRT2 };
            syms.push((s, s));
        }

        // 16 known high-autocorrelation sync symbols (resolves timing, 360° carrier phase, and AGC).
        for &sgn in &SYNC_SIGNS {
            syms.push((sgn * INV_SQRT2, sgn * INV_SQRT2));
        }

        // 32 broadband pseudo-random QPSK symbols for adaptive LMS channel equalizer training.
        syms.extend_from_slice(&EQ_TRAIN_SYMS);

        // Encode arbitrary-width symbols (`bps = 2, 4, 5`) from the MSB-first frame bitstream.
        let mut state_phase: u8 = 0;
        let mask = ((1u32 << bps) - 1) as u8;
        let mut bit_buf: u32 = 0;
        let mut bit_cnt: usize = 0;
        let emit_sym = |val: u8, state_phase: &mut u8, syms: &mut Vec<(f32, f32)>| {
            let pt = match self.profile.scheme {
                QamScheme::Dpsk4 => {
                    *state_phase = (*state_phase + v22_dibit_to_delta_q(val)) & 0b11;
                    dpsk4_point(*state_phase)
                }
                QamScheme::Square16 => {
                    let q_bits = (val >> 2) & 0b11;
                    let sub_bits = val & 0b11;
                    *state_phase = (*state_phase + v22_dibit_to_delta_q(q_bits)) & 0b11;
                    square16_point(*state_phase, sub_bits)
                }
                QamScheme::V29Star16 => {
                    let q1_amp = (val >> 3) & 1;
                    let tribit = val & 0b111;
                    *state_phase = (*state_phase + v29_tribit_to_delta_p(tribit)) & 0b111;
                    v29_point(*state_phase, q1_amp)
                }
                QamScheme::Cross32 => {
                    let q_bits = (val >> 3) & 0b11;
                    let sub_bits = val & 0b111;
                    *state_phase = (*state_phase + v22_dibit_to_delta_q(q_bits)) & 0b11;
                    cross32_point(*state_phase, sub_bits)
                }
            };
            syms.push(pt);
        };

        for &byte in &frame_bytes {
            bit_buf = (bit_buf << 8) | byte as u32;
            bit_cnt += 8;
            while bit_cnt >= bps {
                bit_cnt -= bps;
                let val = ((bit_buf >> bit_cnt) as u8) & mask;
                emit_sym(val, &mut state_phase, &mut syms);
            }
        }
        if bit_cnt > 0 {
            let val = ((bit_buf << (bps - bit_cnt)) as u8) & mask;
            emit_sym(val, &mut state_phase, &mut syms);
        }

        // Trailing zero guard symbols so RRC filter tails decay cleanly to silence.
        syms.extend(std::iter::repeat_n((0.0, 0.0), guard_syms));

        let sps = self.profile.samples_per_symbol;
        let rrc_len = self.rrc.len();
        let half = rrc_len / 2;
        let out_len = syms.len() * sps;
        let mut bb_i = vec![0.0f32; out_len];
        let mut bb_q = vec![0.0f32; out_len];

        // Pulse-shape upsampled complex symbols directly with the unit-energy RRC filter.
        let tx_gain = 0.46 * (sps as f32).sqrt();
        for (sym_idx, &(si, sq)) in syms.iter().enumerate() {
            if si == 0.0 && sq == 0.0 {
                continue;
            }
            let center = sym_idx * sps;
            let si_g = si * tx_gain;
            let sq_g = sq * tx_gain;
            for (k, &h) in self.rrc.iter().enumerate() {
                let dst = center as isize + k as isize - half as isize;
                if dst >= 0 && (dst as usize) < out_len {
                    bb_i[dst as usize] += si_g * h;
                    bb_q[dst as usize] += sq_g * h;
                }
            }
        }

        // Quadrature upconvert to passband carrier frequency `fc`.
        let sr = self.profile.sample_rate as f64;
        let dphi = TAU * (self.profile.carrier_hz as f64) / sr;
        let mut out = Vec::with_capacity(out_len);
        let mut peak = 0.0f32;
        for n in 0..out_len {
            let c = self.carrier_phase.cos() as f32;
            let s = self.carrier_phase.sin() as f32;
            let v = bb_i[n] * c - bb_q[n] * s;
            peak = peak.max(v.abs());
            out.push(v);
            self.carrier_phase += dphi;
            if self.carrier_phase >= TAU {
                self.carrier_phase -= TAU;
            }
        }
        // Linearly back off gain if a high-PAPR 16-QAM sequence ever exceeds 0.92 (never hard-clip!).
        if peak > 0.92 {
            let scale = 0.92 / peak;
            for s in &mut out {
                *s *= scale;
            }
        }
        out
    }
}

/// Half-length of the 9-tap symbol-spaced complex adaptive LMS channel equalizer (`-4..=+4` symbols).
const EQ_HALF: usize = 4;
const EQ_TAPS: usize = 2 * EQ_HALF + 1;

/// 32-symbol broadband pseudo-random QPSK equalizer training sequence (V.29 Segment 3 style)
/// placed right after the 16-symbol sync word so the 9-tap complex NLMS equalizer can invert
/// steep PSTN telephone-line group delay distortion across the entire passband.
const EQ_TRAIN_SYMS: [(f32, f32); 32] = [
    (INV_SQRT2, INV_SQRT2),
    (-INV_SQRT2, INV_SQRT2),
    (-INV_SQRT2, -INV_SQRT2),
    (INV_SQRT2, -INV_SQRT2),
    (INV_SQRT2, -INV_SQRT2),
    (-INV_SQRT2, INV_SQRT2),
    (INV_SQRT2, INV_SQRT2),
    (-INV_SQRT2, -INV_SQRT2),
    (INV_SQRT2, INV_SQRT2),
    (INV_SQRT2, -INV_SQRT2),
    (-INV_SQRT2, -INV_SQRT2),
    (-INV_SQRT2, INV_SQRT2),
    (-INV_SQRT2, INV_SQRT2),
    (INV_SQRT2, INV_SQRT2),
    (INV_SQRT2, -INV_SQRT2),
    (-INV_SQRT2, -INV_SQRT2),
    (-INV_SQRT2, -INV_SQRT2),
    (INV_SQRT2, -INV_SQRT2),
    (-INV_SQRT2, INV_SQRT2),
    (INV_SQRT2, INV_SQRT2),
    (-INV_SQRT2, INV_SQRT2),
    (-INV_SQRT2, -INV_SQRT2),
    (INV_SQRT2, INV_SQRT2),
    (INV_SQRT2, -INV_SQRT2),
    (INV_SQRT2, INV_SQRT2),
    (-INV_SQRT2, -INV_SQRT2),
    (-INV_SQRT2, INV_SQRT2),
    (INV_SQRT2, -INV_SQRT2),
    (-INV_SQRT2, -INV_SQRT2),
    (INV_SQRT2, INV_SQRT2),
    (-INV_SQRT2, INV_SQRT2),
    (INV_SQRT2, INV_SQRT2),
];

enum QamRxState {
    Searching {
        /// `(best_sample_idx, best_corr_score, phase_rad, gain)`
        pending_lock: Option<(usize, f32, f64, f32)>,
    },
    ReceivingHeader {
        sample_pos: f64,
        sps_est: f64,
        phase_hat: f64,
        freq_hat: f64,
        gain_hat: f32,
        eq_re: [f32; EQ_TAPS],
        eq_im: [f32; EQ_TAPS],
        prev_phase_state: u8,
        prev_y: (f32, f32),
        prev_c: (f32, f32),
        bits: Vec<u8>,
    },
    ReceivingPayload {
        header: FrameHeader,
        total_bytes: usize,
        sample_pos: f64,
        sps_est: f64,
        phase_hat: f64,
        freq_hat: f64,
        gain_hat: f32,
        eq_re: [f32; EQ_TAPS],
        eq_im: [f32; EQ_TAPS],
        prev_phase_state: u8,
        prev_y: (f32, f32),
        prev_c: (f32, f32),
        bits: Vec<u8>,
    },
}

/// Coherent/differential passband QAM & DPSK demodulator with RRC matched filter,
/// 2nd-order Costas PLL, and Gardner fractional symbol timing tracker.
pub struct QamDemodulator {
    profile: QamProfile,
    lo_phase: f64,
    lo_dphi: f64,
    rrc: Vec<f32>,
    hist_re: Vec<f32>,
    hist_im: Vec<f32>,
    hist_pos: usize,
    /// RRC-matched complex baseband buffer.
    bb_re: Vec<f32>,
    bb_im: Vec<f32>,
    read_pos: usize,
    search_step: usize,
    state: QamRxState,
    carrier_detect: bool,
    squelch_power: f32,
}

impl QamDemodulator {
    pub fn new(profile: QamProfile) -> Self {
        let rrc = design_rrc(
            profile.samples_per_symbol,
            profile.rrc_alpha,
            profile.rrc_half_span,
        );
        let taps = rrc.len();
        let search_step = if profile.samples_per_symbol >= 60 { 2 } else { 1 };
        let sr = profile.sample_rate as f64;

        Self {
            lo_dphi: TAU * (profile.carrier_hz as f64) / sr,
            profile,
            lo_phase: 0.0,
            rrc,
            hist_re: vec![0.0; taps],
            hist_im: vec![0.0; taps],
            hist_pos: 0,
            bb_re: Vec::with_capacity(16_384),
            bb_im: Vec::with_capacity(16_384),
            read_pos: 0,
            search_step,
            state: QamRxState::Searching { pending_lock: None },
            carrier_detect: false,
            squelch_power: 0.00025,
        }
    }

    /// Downconvert incoming audio by `-fc` and run the RRC matched filter.
    fn push_and_match_filter(&mut self, samples: &[f32]) {
        let taps = self.rrc.len();
        for &x in samples {
            let c = self.lo_phase.cos() as f32;
            let s = self.lo_phase.sin() as f32;
            self.lo_phase += self.lo_dphi;
            if self.lo_phase >= TAU {
                self.lo_phase -= TAU;
            }

            self.hist_re[self.hist_pos] = 2.0 * x * c;
            self.hist_im[self.hist_pos] = -2.0 * x * s;

            let mut z_re = 0.0f32;
            let mut z_im = 0.0f32;
            let mut idx = self.hist_pos;
            for &h in &self.rrc {
                z_re += self.hist_re[idx] * h;
                z_im += self.hist_im[idx] * h;
                if idx == 0 {
                    idx = taps - 1;
                } else {
                    idx -= 1;
                }
            }

            self.hist_pos += 1;
            if self.hist_pos >= taps {
                self.hist_pos = 0;
            }

            self.bb_re.push(z_re);
            self.bb_im.push(z_im);
        }
    }

    /// 4-point Catmull-Rom cubic interpolation of complex baseband at fractional index `pos`.
    ///
    /// Crucial for wideband `sps = 3` (`16,000 Bd` at `48 kHz`) where 2-point linear interpolation
    /// would introduce ~7% amplitude droop near the 9.2 kHz baseband edge.
    #[inline]
    fn sample_bb(&self, pos: f64) -> (f32, f32) {
        #[inline]
        fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
            let t2 = t * t;
            let t3 = t2 * t;
            0.5 * ((2.0 * y1)
                + (-y0 + y2) * t
                + (2.0 * y0 - 5.0 * y1 + 4.0 * y2 - y3) * t2
                + (-y0 + 3.0 * y1 - 3.0 * y2 + y3) * t3)
        }

        let last = self.bb_re.len() - 1;
        let idx = pos.floor().max(0.0) as usize;
        let t = (pos - idx as f64).clamp(0.0, 1.0) as f32;
        let i0 = idx.saturating_sub(1).min(last);
        let i1 = idx.min(last);
        let i2 = (idx + 1).min(last);
        let i3 = (idx + 2).min(last);
        let re = catmull_rom(
            self.bb_re[i0],
            self.bb_re[i1],
            self.bb_re[i2],
            self.bb_re[i3],
            t,
        );
        let im = catmull_rom(
            self.bb_im[i0],
            self.bb_im[i1],
            self.bb_im[i2],
            self.bb_im[i3],
            t,
        );
        (re, im)
    }

    /// Evaluate normalized complex cross-correlation of the 16 sync symbols at fractional `end_pos`.
    #[inline]
    fn sync_correlate_frac(&self, end_pos: f64) -> (f32, f64, f32, f32) {
        let sps = self.profile.samples_per_symbol as f64;
        let mut c_re = 0.0f64;
        let mut c_im = 0.0f64;
        let mut sig_energy = 0.0f64;

        for (k, &sgn) in SYNC_SIGNS.iter().enumerate() {
            let pos = end_pos - (SYNC_SIGNS.len() - 1 - k) as f64 * sps;
            let (zrf, zif) = self.sample_bb(pos);
            let zr = zrf as f64;
            let zi = zif as f64;
            sig_energy += zr * zr + zi * zi;

            let sr = (sgn * INV_SQRT2) as f64;
            let si = sr;
            c_re += zr * sr + zi * si;
            c_im += zi * sr - zr * si;
        }

        let corr_mag = c_re.hypot(c_im);
        let ref_energy = SYNC_SIGNS.len() as f64;
        let denom = (sig_energy * ref_energy).sqrt().max(1e-12);
        let norm_corr = (corr_mag / denom) as f32;
        let phase_rad = c_im.atan2(c_re);
        let gain = (corr_mag / ref_energy) as f32;
        let avg_power = (sig_energy / ref_energy) as f32;
        (norm_corr, phase_rad, gain, avg_power)
    }

    /// Evaluate normalized complex cross-correlation of the 16 sync symbols ending at `end_idx`.
    ///
    /// Returns `(norm_corr, carrier_phase_rad, agc_gain, avg_power)`.
    #[inline]
    fn sync_correlate(&self, end_idx: usize) -> (f32, f64, f32, f32) {
        let sps = self.profile.samples_per_symbol;
        let mut c_re = 0.0f64;
        let mut c_im = 0.0f64;
        let mut sig_energy = 0.0f64;

        // `SYNC_SIGNS[k]` has complex value `sgn * (1 + j) / sqrt(2)`, so `conj(s_k) = sgn * (1 - j) / sqrt(2)`.
        for (k, &sgn) in SYNC_SIGNS.iter().enumerate() {
            let idx = end_idx - (SYNC_SIGNS.len() - 1 - k) * sps;
            let zr = self.bb_re[idx] as f64;
            let zi = self.bb_im[idx] as f64;
            sig_energy += zr * zr + zi * zi;

            let sr = (sgn * INV_SQRT2) as f64;
            let si = sr;
            // z * conj(s) = (zr*sr + zi*si) + j*(zi*sr - zr*si)
            c_re += zr * sr + zi * si;
            c_im += zi * sr - zr * si;
        }

        let corr_mag = c_re.hypot(c_im);
        let ref_energy = SYNC_SIGNS.len() as f64; // Each sync symbol has unit magnitude `|s_k|^2 = 1`.
        let denom = (sig_energy * ref_energy).sqrt().max(1e-12);
        let norm_corr = (corr_mag / denom) as f32;
        let phase_rad = c_im.atan2(c_re);
        let gain = (corr_mag / ref_energy) as f32;
        let avg_power = (sig_energy / ref_energy) as f32;
        (norm_corr, phase_rad, gain, avg_power)
    }

    /// Nearest-neighbor decision + differential bit decode + real I/Q constellation point.
    #[inline]
    fn decide_symbol(
        &self,
        yi: f32,
        yq: f32,
        prev_phase_state: u8,
    ) -> (u8, u8, (f32, f32), ConstellationPoint) {
        const UI_SCALE: f32 = 0.86;
        match self.profile.scheme {
            QamScheme::Dpsk4 => {
                let q = quadrant_of(yi, yq);
                let (ci, cq) = dpsk4_point(q);
                let dq = (q + 4 - prev_phase_state) & 0b11;
                let dibit = v22_delta_q_to_dibit(dq);
                let evm = (yi - ci).hypot(yq - cq);
                let pt = ConstellationPoint {
                    x: (yi * UI_SCALE).clamp(-1.12, 1.12),
                    y: (yq * UI_SCALE).clamp(-1.12, 1.12),
                    symbol: q,
                    evm,
                };
                (dibit, q, (ci, cq), pt)
            }
            QamScheme::Square16 => {
                let q = quadrant_of(yi, yq);
                let mut best_sub = 0u8;
                let mut best_dist = f32::MAX;
                let mut best_c = (0.0f32, 0.0f32);
                for sub in 0..4u8 {
                    let (ci, cq) = square16_point(q, sub);
                    let d = (yi - ci) * (yi - ci) + (yq - cq) * (yq - cq);
                    if d < best_dist {
                        best_dist = d;
                        best_sub = sub;
                        best_c = (ci, cq);
                    }
                }
                let dq = (q + 4 - prev_phase_state) & 0b11;
                let q_bits = v22_delta_q_to_dibit(dq);
                let quadbit = (q_bits << 2) | best_sub;
                // Normalize EVM against average symbol spacing (`2 / sqrt(18) = 0.4714`).
                let evm = best_dist.sqrt() / 0.4714;
                let pt = ConstellationPoint {
                    x: (yi * UI_SCALE).clamp(-1.12, 1.12),
                    y: (yq * UI_SCALE).clamp(-1.12, 1.12),
                    symbol: q,
                    evm,
                };
                (quadbit, q, best_c, pt)
            }
            QamScheme::V29Star16 => {
                let mut best_p = 0u8;
                let mut best_amp = 0u8;
                let mut best_dist = f32::MAX;
                let mut best_c = (0.0f32, 0.0f32);
                for p in 0..8u8 {
                    for amp_bit in 0..2u8 {
                        let (ci, cq) = v29_point(p, amp_bit);
                        let d = (yi - ci) * (yi - ci) + (yq - cq) * (yq - cq);
                        if d < best_dist {
                            best_dist = d;
                            best_p = p;
                            best_amp = amp_bit;
                            best_c = (ci, cq);
                        }
                    }
                }
                let dp = (best_p + 8 - prev_phase_state) & 0b111;
                let tribit = v29_delta_p_to_tribit(dp);
                let quadbit = (best_amp << 3) | tribit;
                // Normalize EVM against V.29 minimum constellation spacing (`2 / 5 = 0.40`).
                let evm = best_dist.sqrt() / 0.40;
                let pt = ConstellationPoint {
                    x: (yi * UI_SCALE).clamp(-1.12, 1.12),
                    y: (yq * UI_SCALE).clamp(-1.12, 1.12),
                    symbol: best_p / 2,
                    evm,
                };
                (quadbit, best_p, best_c, pt)
            }
            QamScheme::Cross32 => {
                let q = quadrant_of(yi, yq);
                let mut best_sub = 0u8;
                let mut best_dist = f32::MAX;
                let mut best_c = (0.0f32, 0.0f32);
                for sub in 0..8u8 {
                    let (ci, cq) = cross32_point(q, sub);
                    let d = (yi - ci) * (yi - ci) + (yq - cq) * (yq - cq);
                    if d < best_dist {
                        best_dist = d;
                        best_sub = sub;
                        best_c = (ci, cq);
                    }
                }
                let dq = (q + 4 - prev_phase_state) & 0b11;
                let q_bits = v22_delta_q_to_dibit(dq);
                let sym5 = (q_bits << 3) | best_sub;
                // Normalize EVM against 32-Cross QAM minimum spacing (`2 / sqrt(34) = 0.3430`).
                let evm = best_dist.sqrt() / 0.3430;
                let pt = ConstellationPoint {
                    x: (yi * UI_SCALE).clamp(-1.12, 1.12),
                    y: (yq * UI_SCALE).clamp(-1.12, 1.12),
                    symbol: q,
                    evm,
                };
                (sym5, q, best_c, pt)
            }
        }
    }

    /// Estimate initial carrier frequency offset (`rad/symbol`) across the 48 known training symbols
    /// (16 sync + 32 broadband QPSK) so the Costas PLL starts frequency-locked from symbol 0.
    fn estimate_initial_freq_offset(&self, sync_end_pos: f64) -> f64 {
        let sps = self.profile.samples_per_symbol as f64;
        let sync_len = SYNC_SIGNS.len() as isize;
        let mut train_targets: Vec<(f32, f32)> =
            Vec::with_capacity(SYNC_SIGNS.len() + EQ_TRAIN_SYMS.len());
        for &sgn in &SYNC_SIGNS {
            train_targets.push((sgn * INV_SQRT2, sgn * INV_SQRT2));
        }
        train_targets.extend_from_slice(&EQ_TRAIN_SYMS);

        let half = train_targets.len() / 2;
        let mut c1_re = 0.0f64;
        let mut c1_im = 0.0f64;
        let mut c2_re = 0.0f64;
        let mut c2_im = 0.0f64;

        for (k, &(di, dq)) in train_targets.iter().enumerate() {
            let offset_syms = k as isize - (sync_len - 1);
            let pos = sync_end_pos + (offset_syms as f64) * sps;
            if pos < 1.0 || (pos.ceil() as usize) + 2 >= self.bb_re.len() {
                continue;
            }
            let (zr, zi) = self.sample_bb(pos);
            let pr = zr as f64 * di as f64 + zi as f64 * dq as f64;
            let pi = zi as f64 * di as f64 - zr as f64 * dq as f64;
            if k < half {
                c1_re += pr;
                c1_im += pi;
            } else {
                c2_re += pr;
                c2_im += pi;
            }
        }
        let ph1 = c1_im.atan2(c1_re);
        let ph2 = c2_im.atan2(c2_re);
        let mut dph = ph2 - ph1;
        while dph > std::f64::consts::PI {
            dph -= TAU;
        }
        while dph < -std::f64::consts::PI {
            dph += TAU;
        }
        (dph / half as f64).clamp(-0.04, 0.04)
    }

    /// Train the 9-tap complex NLMS equalizer over the 16 sync + 32 broadband QPSK training symbols
    /// (48 total known symbols) to cancel analog PSTN / audio-interface group delay distortion (ISI).
    fn train_lms_equalizer(
        &self,
        sync_end_pos: f64,
        phase_hat: f64,
        freq_hat: f64,
        gain_hat: f32,
    ) -> ([f32; EQ_TAPS], [f32; EQ_TAPS]) {
        let mut eq_re = [0.0f32; EQ_TAPS];
        let mut eq_im = [0.0f32; EQ_TAPS];
        eq_re[EQ_HALF] = 1.0;

        let sps = self.profile.samples_per_symbol as f64;
        let inv_g = 1.0 / gain_hat.max(1e-5);

        // 16 sync symbols (ending at `sync_end_pos`) + 32 broadband QPSK training symbols (right after).
        let mut train_targets: Vec<(f32, f32)> =
            Vec::with_capacity(SYNC_SIGNS.len() + EQ_TRAIN_SYMS.len());
        for &sgn in &SYNC_SIGNS {
            train_targets.push((sgn * INV_SQRT2, sgn * INV_SQRT2));
        }
        train_targets.extend_from_slice(&EQ_TRAIN_SYMS);

        let sync_len = SYNC_SIGNS.len() as isize;
        let mu = 0.18f32;
        for _pass in 0..40 {
            for (k, &(di, dq)) in train_targets.iter().enumerate() {
                let offset_syms = k as isize - (sync_len - 1);
                let sym_pos = sync_end_pos + (offset_syms as f64) * sps;
                if sym_pos < (EQ_HALF as f64) * sps + 1.0 {
                    continue;
                }
                let local_phase = phase_hat + (offset_syms as f64) * freq_hat;
                let cos_p = (-local_phase).cos() as f32;
                let sin_p = (-local_phase).sin() as f32;

                let mut x_re = [0.0f32; EQ_TAPS];
                let mut x_im = [0.0f32; EQ_TAPS];
                let mut x_pow = 0.0f32;
                for m in 0..EQ_TAPS {
                    let tap_pos = sym_pos + (m as isize - EQ_HALF as isize) as f64 * sps;
                    if tap_pos >= 1.0 && (tap_pos.ceil() as usize) + 2 < self.bb_re.len() {
                        let (zi, zq) = self.sample_bb(tap_pos);
                        let ri = (zi * cos_p - zq * sin_p) * inv_g;
                        let rq = (zi * sin_p + zq * cos_p) * inv_g;
                        x_re[m] = ri;
                        x_im[m] = rq;
                        x_pow += ri * ri + rq * rq;
                    }
                }
                let mut yi = 0.0f32;
                let mut yq = 0.0f32;
                for m in 0..EQ_TAPS {
                    yi += eq_re[m] * x_re[m] - eq_im[m] * x_im[m];
                    yq += eq_re[m] * x_im[m] + eq_im[m] * x_re[m];
                }
                let ei = di - yi;
                let eq = dq - yq;
                let step = mu / (x_pow + 0.5);
                for m in 0..EQ_TAPS {
                    eq_re[m] += step * (ei * x_re[m] + eq * x_im[m]);
                    eq_im[m] += step * (eq * x_re[m] - ei * x_im[m]);
                }
            }
        }
        (eq_re, eq_im)
    }

    /// Process one data symbol using 9-tap Complex LMS Equalizer, 2nd-order Costas PLL,
    /// decision-directed baseband AGC, and zero-self-noise Mueller-Müller TED.
    #[allow(clippy::too_many_arguments)]
    fn step_tracking_symbol(
        &self,
        sample_pos: &mut f64,
        sps_est: &mut f64,
        phase_hat: &mut f64,
        freq_hat: &mut f64,
        gain_hat: &mut f32,
        eq_re: &mut [f32; EQ_TAPS],
        eq_im: &mut [f32; EQ_TAPS],
        prev_phase_state: &mut u8,
        prev_y: &mut (f32, f32),
        prev_c: &mut (f32, f32),
    ) -> (u8, ConstellationPoint) {
        let sps = self.profile.samples_per_symbol as f64;
        let inv_g = 1.0 / (*gain_hat).max(1e-5);
        let cos_p = (-*phase_hat).cos() as f32;
        let sin_p = (-*phase_hat).sin() as f32;

        // Collect 9 symbol-spaced complex inputs around `sample_pos` and apply equalizer.
        let mut x_re = [0.0f32; EQ_TAPS];
        let mut x_im = [0.0f32; EQ_TAPS];
        let mut x_pow = 0.0f32;
        let mut yi = 0.0f32;
        let mut yq = 0.0f32;

        for m in 0..EQ_TAPS {
            let tap_pos = (*sample_pos + (m as isize - EQ_HALF as isize) as f64 * *sps_est).max(0.0);
            let (zi, zq) = self.sample_bb(tap_pos);
            let ri = (zi * cos_p - zq * sin_p) * inv_g;
            let rq = (zi * sin_p + zq * cos_p) * inv_g;
            x_re[m] = ri;
            x_im[m] = rq;
            x_pow += ri * ri + rq * rq;
            yi += eq_re[m] * ri - eq_im[m] * rq;
            yq += eq_re[m] * rq + eq_im[m] * ri;
        }

        let (sym_bits, next_phase_state, (ci, cq), pt) =
            self.decide_symbol(yi, yq, *prev_phase_state);
        *prev_phase_state = next_phase_state;

        // Gentle decision-directed side-tap adaptation (slightly softer for denser 32-Cross QAM).
        let (eq_mu, pll_kp, pll_ki, ted_kp, ted_ki, agc_kp) = match self.profile.scheme {
            QamScheme::Cross32 => (0.0025f32, 0.032f64, 0.0008f64, 0.018f64, 0.00035f64, 0.025f32),
            _ => (0.004f32, 0.045f64, 0.0012f64, 0.025f64, 0.0005f64, 0.045f32),
        };
        let ei = ci - yi;
        let eq = cq - yq;
        let step = eq_mu / (x_pow + 0.5);
        for m in 0..EQ_TAPS {
            // Keep center tap `(eq_re[EQ_HALF], eq_im[EQ_HALF])` anchored so equalizer side-taps
            // track ISI cleanly without fighting `gain_hat` or the Costas `phase_hat` loop.
            if m != EQ_HALF {
                eq_re[m] = (eq_re[m] + step * (ei * x_re[m] + eq * x_im[m])).clamp(-2.5, 2.5);
                eq_im[m] = (eq_im[m] + step * (eq * x_re[m] - ei * x_im[m])).clamp(-2.5, 2.5);
            }
        }

        // 2nd-order decision-directed Costas carrier phase & frequency loop + ML-weighted radial AGC.
        let c_pow_exact = (ci * ci + cq * cq).max(1e-4);
        let phase_err = (((yq * ci - yi * cq) / c_pow_exact.max(0.15)) as f64).clamp(-0.5, 0.5);
        *freq_hat = (*freq_hat + pll_ki * phase_err).clamp(-0.05, 0.05);
        *phase_hat += pll_kp * phase_err + *freq_hat;

        // Unbiased radial gain error weighted by symbol energy `|c|^2`: zero bias on inner rings
        // (V.29 16-Star has |c|^2 = 0.08, 32-Cross QAM has |c|^2 = 0.059) while prioritizing
        // high-SNR outer constellation points.
        let amp_err = ((yi * ci + yq * cq) - c_pow_exact).clamp(-0.35, 0.35);
        *gain_hat = (*gain_hat * (1.0 + agc_kp * amp_err)).max(1e-5);

        // Decision-Directed Mueller-Müller Timing Error Detector (zero pattern self-noise on 16/32-QAM!).
        // `e_mm = Re(prev_c* * y - c* * prev_y)` is negative when sampling late, positive when early.
        let mm_raw =
            ((prev_c.0 * yi + prev_c.1 * yq) - (ci * prev_y.0 + cq * prev_y.1)) as f64;
        let mm_norm = ((ci * ci + cq * cq + prev_c.0 * prev_c.0 + prev_c.1 * prev_c.1) as f64)
            .max(0.5);
        let e_mm = (mm_raw / mm_norm).clamp(-0.8, 0.8);

        let max_drift = sps * 0.002;
        *sps_est = (*sps_est + ted_ki * sps * e_mm).clamp(sps - max_drift, sps + max_drift);
        let prop_corr = (ted_kp * sps * e_mm).clamp(-0.15, 0.15);

        *prev_y = (yi, yq);
        *prev_c = (ci, cq);
        *sample_pos += *sps_est + prop_corr;

        (sym_bits, pt)
    }
}

impl ModemDemodulator for QamDemodulator {
    fn process_samples(&mut self, samples: &[f32]) -> DemodOutput {
        self.push_and_match_filter(samples);

        let sps = self.profile.samples_per_symbol;
        let bps = self.profile.bits_per_symbol;
        let sync_span = (SYNC_SIGNS.len() - 1) * sps;
        let mut frames = Vec::new();
        let mut constellation_points = Vec::new();
        let mut new_sync_locks = 0u64;
        let mut new_header_errors = 0u64;

        loop {
            let cur_state =
                std::mem::replace(&mut self.state, QamRxState::Searching { pending_lock: None });
            match cur_state {
                QamRxState::Searching { mut pending_lock } => {
                    if let Some((best_pos, _score, _ph, _g)) = pending_lock {
                        // Wait until both the peak-pick window AND the 32 equalizer training symbols
                        // (plus EQ_HALF + cubic interpolator lookahead) are buffered before training!
                        let needed_end = best_pos + (EQ_TRAIN_SYMS.len() + EQ_HALF + 2) * sps + 4;
                        if self.read_pos >= best_pos + (sps / 2).max(2) {
                            if self.bb_re.len() <= needed_end {
                                self.state = QamRxState::Searching { pending_lock };
                                break;
                            }
                            // Refine peak to 1-sample resolution around `best_pos`.
                            let lo = best_pos.saturating_sub(self.search_step).max(sync_span);
                            let hi = (best_pos + self.search_step).min(self.bb_re.len() - 1);
                            let mut ref_pos = best_pos;
                            let mut ref_score = -1.0f32;
                            let mut ref_phase = 0.0f64;
                            let mut ref_gain = 1.0f32;
                            for p in lo..=hi {
                                let (nc, ph, g, _) = self.sync_correlate(p);
                                if nc > ref_score {
                                    ref_score = nc;
                                    ref_pos = p;
                                    ref_phase = ph;
                                    ref_gain = g;
                                }
                            }

                            // 3-point parabolic sub-sample peak refinement (critical at `sps = 3`!).
                            let mut ref_pos_f = ref_pos as f64;
                            if ref_pos > sync_span + 1 && ref_pos + 2 < self.bb_re.len() {
                                let y_m = self.sync_correlate(ref_pos - 1).0 as f64;
                                let y_0 = ref_score as f64;
                                let y_p = self.sync_correlate(ref_pos + 1).0 as f64;
                                let denom = y_m - 2.0 * y_0 + y_p;
                                if denom < -1e-6 {
                                    let delta = (0.5 * (y_m - y_p) / denom).clamp(-0.5, 0.5);
                                    ref_pos_f += delta;
                                    let (_, ph_f, g_f, _) = self.sync_correlate_frac(ref_pos_f);
                                    ref_phase = ph_f;
                                    ref_gain = g_f;
                                }
                            }

                            // Estimate carrier frequency offset and train 9-tap complex NLMS equalizer.
                            let gain_clean = ref_gain.max(1e-4);
                            let init_freq = self.estimate_initial_freq_offset(ref_pos_f);
                            let (eq_re, eq_im) = self.train_lms_equalizer(
                                ref_pos_f,
                                ref_phase,
                                init_freq,
                                gain_clean,
                            );

                            let advance_syms = EQ_TRAIN_SYMS.len() + 1;
                            let first_header_pos = ref_pos_f + (advance_syms * sps) as f64;
                            let first_header_phase = ref_phase + (advance_syms as f64) * init_freq;
                            let last_y = EQ_TRAIN_SYMS[EQ_TRAIN_SYMS.len() - 1];
                            self.state = QamRxState::ReceivingHeader {
                                sample_pos: first_header_pos,
                                sps_est: sps as f64,
                                phase_hat: first_header_phase,
                                freq_hat: init_freq,
                                gain_hat: gain_clean,
                                eq_re,
                                eq_im,
                                prev_phase_state: 0,
                                prev_y: last_y,
                                prev_c: last_y,
                                bits: Vec::with_capacity(HEADER_LEN * 8),
                            };
                            new_sync_locks += 1;
                            continue;
                        }
                    }

                    if self.read_pos < sync_span {
                        self.read_pos = sync_span;
                    }
                    if self.read_pos >= self.bb_re.len() {
                        self.state = QamRxState::Searching { pending_lock };
                        break;
                    }

                    let pwr = self.bb_re[self.read_pos] * self.bb_re[self.read_pos]
                        + self.bb_im[self.read_pos] * self.bb_im[self.read_pos];
                    if pwr < self.squelch_power && pending_lock.is_none() {
                        self.carrier_detect = false;
                        self.read_pos += (sps / 4).max(self.search_step);
                        self.state = QamRxState::Searching { pending_lock };
                        continue;
                    }

                    let (norm_corr, phase_rad, gain, avg_pwr) = self.sync_correlate(self.read_pos);
                    self.carrier_detect = avg_pwr >= self.squelch_power;

                    if avg_pwr >= self.squelch_power && norm_corr >= 0.78 {
                        match pending_lock {
                            Some((ref mut bp, ref mut bs, ref mut bph, ref mut bg)) => {
                                if norm_corr > *bs {
                                    *bp = self.read_pos;
                                    *bs = norm_corr;
                                    *bph = phase_rad;
                                    *bg = gain;
                                }
                            }
                            None => {
                                pending_lock = Some((self.read_pos, norm_corr, phase_rad, gain));
                            }
                        }
                    }

                    self.read_pos += self.search_step;
                    self.state = QamRxState::Searching { pending_lock };
                }

                QamRxState::ReceivingHeader {
                    mut sample_pos,
                    mut sps_est,
                    mut phase_hat,
                    mut freq_hat,
                    mut gain_hat,
                    mut eq_re,
                    mut eq_im,
                    mut prev_phase_state,
                    mut prev_y,
                    mut prev_c,
                    mut bits,
                } => {
                    let lookahead = (EQ_HALF + 1) * sps + 3;
                    if (sample_pos.ceil() as usize) + lookahead >= self.bb_re.len() {
                        self.state = QamRxState::ReceivingHeader {
                            sample_pos,
                            sps_est,
                            phase_hat,
                            freq_hat,
                            gain_hat,
                            eq_re,
                            eq_im,
                            prev_phase_state,
                            prev_y,
                            prev_c,
                            bits,
                        };
                        break;
                    }

                    let (sym_bits, pt) = self.step_tracking_symbol(
                        &mut sample_pos,
                        &mut sps_est,
                        &mut phase_hat,
                        &mut freq_hat,
                        &mut gain_hat,
                        &mut eq_re,
                        &mut eq_im,
                        &mut prev_phase_state,
                        &mut prev_y,
                        &mut prev_c,
                    );
                    self.carrier_detect = true;
                    constellation_points.push(pt);
                    for b in (0..bps).rev() {
                        bits.push((sym_bits >> b) & 1);
                    }

                    if bits.len() >= HEADER_LEN * 8 {
                        let leftover_bits = bits.split_off(HEADER_LEN * 8);
                        let hdr_bytes = bits_to_bytes(&bits);
                        let hdr_arr: [u8; HEADER_LEN] = hdr_bytes[..HEADER_LEN].try_into().unwrap();
                        if let Some(header) = parse_header(&hdr_arr) {
                            let total_bytes = header.payload_len + CRC32_LEN;
                            let mut payload_bits = Vec::with_capacity(total_bytes * 8 + bps);
                            payload_bits.extend_from_slice(&leftover_bits);
                            self.state = QamRxState::ReceivingPayload {
                                header,
                                total_bytes,
                                sample_pos,
                                sps_est,
                                phase_hat,
                                freq_hat,
                                gain_hat,
                                eq_re,
                                eq_im,
                                prev_phase_state,
                                prev_y,
                                prev_c,
                                bits: payload_bits,
                            };
                        } else {
                            new_header_errors += 1;
                            self.read_pos = (sample_pos as usize).min(self.bb_re.len());
                            self.state = QamRxState::Searching { pending_lock: None };
                        }
                    } else {
                        self.state = QamRxState::ReceivingHeader {
                            sample_pos,
                            sps_est,
                            phase_hat,
                            freq_hat,
                            gain_hat,
                            eq_re,
                            eq_im,
                            prev_phase_state,
                            prev_y,
                            prev_c,
                            bits,
                        };
                    }
                }

                QamRxState::ReceivingPayload {
                    header,
                    total_bytes,
                    mut sample_pos,
                    mut sps_est,
                    mut phase_hat,
                    mut freq_hat,
                    mut gain_hat,
                    mut eq_re,
                    mut eq_im,
                    mut prev_phase_state,
                    mut prev_y,
                    mut prev_c,
                    mut bits,
                } => {
                    let lookahead = (EQ_HALF + 1) * sps + 3;
                    if (sample_pos.ceil() as usize) + lookahead >= self.bb_re.len() {
                        self.state = QamRxState::ReceivingPayload {
                            header,
                            total_bytes,
                            sample_pos,
                            sps_est,
                            phase_hat,
                            freq_hat,
                            gain_hat,
                            eq_re,
                            eq_im,
                            prev_phase_state,
                            prev_y,
                            prev_c,
                            bits,
                        };
                        break;
                    }

                    let (sym_bits, pt) = self.step_tracking_symbol(
                        &mut sample_pos,
                        &mut sps_est,
                        &mut phase_hat,
                        &mut freq_hat,
                        &mut gain_hat,
                        &mut eq_re,
                        &mut eq_im,
                        &mut prev_phase_state,
                        &mut prev_y,
                        &mut prev_c,
                    );
                    self.carrier_detect = true;
                    constellation_points.push(pt);
                    for b in (0..bps).rev() {
                        bits.push((sym_bits >> b) & 1);
                    }

                    if bits.len() >= total_bytes * 8 {
                        let body = bits_to_bytes(&bits[..total_bytes * 8]);
                        let (payload, crc_ok) =
                            decode_body(header, &body, self.profile.scrambler);
                        let total_syms = CLOCK_WAKE_SYMS
                            + SYNC_SIGNS.len()
                            + EQ_TRAIN_SYMS.len()
                            + ((HEADER_LEN + header.payload_len + CRC32_LEN) * 8).div_ceil(bps);
                        let airtime_ms = (total_syms as f32
                            / self.profile.preset.baud_rate() as f32)
                            * 1000.0;
                        frames.push(DecodedFrame {
                            flags: header.flags,
                            payload,
                            crc_ok,
                            airtime_ms,
                        });
                        self.read_pos = (sample_pos as usize).min(self.bb_re.len());
                        self.state = QamRxState::Searching { pending_lock: None };
                    } else {
                        self.state = QamRxState::ReceivingPayload {
                            header,
                            total_bytes,
                            sample_pos,
                            sps_est,
                            phase_hat,
                            freq_hat,
                            gain_hat,
                            eq_re,
                            eq_im,
                            prev_phase_state,
                            prev_y,
                            prev_c,
                            bits,
                        };
                    }
                }
            }
        }

        // Compact old baseband samples once far past sync_span.
        let keep_floor = match self.state {
            QamRxState::Searching { pending_lock } => {
                let p = pending_lock.map(|(bp, _, _, _)| bp).unwrap_or(self.read_pos);
                p.saturating_sub(sync_span + (EQ_HALF + 8) * sps)
            }
            QamRxState::ReceivingHeader { sample_pos, .. }
            | QamRxState::ReceivingPayload { sample_pos, .. } => {
                (sample_pos as usize).saturating_sub((EQ_HALF + 2) * sps)
            }
        };
        if keep_floor > 4096 {
            self.bb_re.drain(0..keep_floor);
            self.bb_im.drain(0..keep_floor);
            self.read_pos = self.read_pos.saturating_sub(keep_floor);
            match &mut self.state {
                QamRxState::Searching {
                    pending_lock: Some((ref mut bp, _, _, _)),
                } => {
                    *bp = bp.saturating_sub(keep_floor);
                }
                QamRxState::ReceivingHeader {
                    ref mut sample_pos, ..
                }
                | QamRxState::ReceivingPayload {
                    ref mut sample_pos, ..
                } => {
                    *sample_pos -= keep_floor as f64;
                }
                _ => {}
            }
        }

        DemodOutput {
            frames,
            constellation_points,
            carrier_detect: self.carrier_detect,
            new_sync_locks,
            new_header_errors,
        }
    }
}

#[inline]
fn quadrant_of(i: f32, q: f32) -> u8 {
    match (i >= 0.0, q >= 0.0) {
        (true, true) => 0,
        (false, true) => 1,
        (false, false) => 2,
        (true, false) => 3,
    }
}

fn bits_to_bytes(bits: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bits.len() / 8);
    for chunk in bits.as_chunks::<8>().0 {
        let mut b = 0u8;
        for &bit in chunk {
            b = (b << 1) | (bit & 1);
        }
        out.push(b);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::framing::FLAG_IPV4;
    use crate::dsp::rrc::PstnLineFilter;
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
    fn all_qam_dpsk_standards_roundtrip_arbitrary_offset_and_phase() {
        let payload: Vec<u8> = (0u8..96).collect();
        let presets = [
            ModemPreset::V22,
            ModemPreset::V22bis,
            ModemPreset::V32_4800,
            ModemPreset::V29_9600,
            ModemPreset::V32_9600,
        ];

        for preset in presets {
            for &init_phase_deg in &[0.0f64, 37.0, 143.0, 261.0] {
                let profile = QamProfile::for_standard(preset, false);
                let mut tx = QamModulator::new(profile.clone());
                tx.carrier_phase = init_phase_deg.to_radians();
                let mut rx = QamDemodulator::new(profile);

                let mut audio = vec![0.0f32; 47];
                audio.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload));
                audio.extend(std::iter::repeat_n(0.0f32, 600));

                let mut decoded = Vec::new();
                let mut pts = Vec::new();
                for chunk in audio.chunks(256) {
                    let out = rx.process_samples(chunk);
                    decoded.extend(out.frames);
                    pts.extend(out.constellation_points);
                }

                assert_eq!(
                    decoded.len(),
                    1,
                    "{:?} phase={}deg failed to lock",
                    preset,
                    init_phase_deg
                );
                assert!(decoded[0].crc_ok, "{:?} CRC failed", preset);
                assert_eq!(decoded[0].payload, payload);
                let avg_evm = pts.iter().map(|p| p.evm).sum::<f32>() / pts.len().max(1) as f32;
                assert!(
                    avg_evm < 0.12,
                    "{:?} clean EVM too high: {:.4}",
                    preset,
                    avg_evm
                );
            }
        }
    }

    #[test]
    fn v22_and_v22bis_simultaneous_mono_fdd_separation() {
        for preset in [ModemPreset::V22, ModemPreset::V22bis] {
            let payload_a = b"V.22bis 1200 Hz Originate 16-QAM payload!!".to_vec();
            let payload_b = b"V.22bis 2400 Hz Answerer 16-QAM response!!".to_vec();

            let mut tx_a = QamModulator::new(QamProfile::for_standard(preset, false));
            let mut rx_b = QamDemodulator::new(QamProfile::for_standard(preset, false));
            let mut tx_b = QamModulator::new(QamProfile::for_standard(preset, true));
            let mut rx_a = QamDemodulator::new(QamProfile::for_standard(preset, true));

            let sig_a = tx_a.modulate_frame(FLAG_IPV4, &payload_a);
            let sig_b = tx_b.modulate_frame(FLAG_IPV4, &payload_b);

            let len = sig_a.len().max(sig_b.len()) + 900;
            let mut mono = vec![0.0f32; len];
            for i in 0..sig_a.len() {
                mono[55 + i] += sig_a[i] * 0.5;
            }
            for i in 0..sig_b.len() {
                mono[89 + i] += sig_b[i] * 0.5;
            }
            add_awgn(&mut mono, 24.0, 22);

            let out_a = rx_a.process_samples(&mono);
            let out_b = rx_b.process_samples(&mono);
            assert_eq!(out_a.frames.len(), 1, "{:?} A rx failed", preset);
            assert!(out_a.frames[0].crc_ok);
            assert_eq!(out_a.frames[0].payload, payload_b);
            assert_eq!(out_b.frames.len(), 1, "{:?} B rx failed", preset);
            assert!(out_b.frames[0].crc_ok);
            assert_eq!(out_b.frames[0].payload, payload_a);
        }
    }

    #[test]
    fn v29_and_v32_9600_pstn_line_and_100ppm_drift() {
        let payload: Vec<u8> = (0..576).map(|i| (i * 41) as u8).collect();
        for preset in [ModemPreset::V29_9600, ModemPreset::V32_9600] {
            let profile = QamProfile::for_standard(preset, false);
            let mut tx = QamModulator::new(profile.clone());
            let raw = tx.modulate_frame(FLAG_IPV4, &payload);

            // Isolate which impairment contributes to EVM:
            for (tag, use_pstn, ratio, snr) in [
                ("clean", false, 1.0_f64, 99.0_f32),
                ("pstn_only", true, 1.0_f64, 99.0_f32),
                ("drift_only", false, 1.0001_f64, 99.0_f32),
                ("pstn+drift+24dB", true, 1.0001_f64, 24.0_f32),
            ] {
                let mut rx = QamDemodulator::new(profile.clone());
                let mut pstn = PstnLineFilter::new(SAMPLE_RATE);
                let drifted_len = ((raw.len() as f64) / ratio) as usize;
                let mut sig = vec![0.0f32; 41];
                for i in 0..drifted_len {
                    let src = i as f64 * ratio;
                    let idx = src as usize;
                    let frac = (src - idx as f64) as f32;
                    let s0 = raw[idx.min(raw.len() - 1)];
                    let s1 = raw[(idx + 1).min(raw.len() - 1)];
                    let v = s0 + (s1 - s0) * frac;
                    sig.push(if use_pstn { pstn.process(v) } else { v });
                }
                sig.extend(std::iter::repeat_n(0.0f32, 400));
                if snr < 50.0 {
                    add_awgn(&mut sig, snr, 9600);
                }
                let out = rx.process_samples(&sig);
                let pts = &out.constellation_points;
                let avg = pts.iter().map(|p| p.evm).sum::<f32>() / pts.len().max(1) as f32;
                let ok = out.frames.first().map(|f| f.crc_ok).unwrap_or(false);
                println!("{:?} [{}]: frames={} crc_ok={} avg_evm={:.4}", preset, tag, out.frames.len(), ok, avg);
                if tag == "pstn+drift+24dB" {
                    assert_eq!(out.frames.len(), 1, "{:?} drifted+PSTN failed", preset);
                    assert!(ok, "{:?} CRC failed", preset);
                    assert_eq!(out.frames[0].payload, payload);
                }
            }
        }
    }

    #[test]
    fn repro_v32_9600_back_to_back_random_576b_http_burst() {
        let profile = QamProfile::for_standard(ModemPreset::V32_9600, false);
        let mut tx = QamModulator::new(profile.clone());
        let mut rx = QamDemodulator::new(profile);
        let mut rng = StdRng::seed_from_u64(0xDEAD_BEEF_1600);

        let mut stream = vec![0.0f32; 128];
        let mut expected = Vec::new();
        let mut max_peak = 0.0f32;
        let mut clipped_frames = 0usize;
        for idx in 0..100 {
            let mut pkt = vec![0u8; 576];
            match idx % 5 {
                0 => pkt.fill(0x00),
                1 => pkt.fill(0xFF),
                2 => {
                    for (j, b) in pkt.iter_mut().enumerate() {
                        *b = if j % 2 == 0 { 0x55 } else { 0xAA };
                    }
                }
                _ => rng.fill(&mut pkt[..]),
            }
            let pcm = tx.modulate_frame(FLAG_IPV4, &pkt);
            let p = pcm.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
            max_peak = max_peak.max(p);
            if p >= 0.979 {
                clipped_frames += 1;
            }
            stream.extend_from_slice(&pcm);
            stream.extend(std::iter::repeat_n(0.0f32, 480));
            expected.push(pkt);
        }
        stream.extend(std::iter::repeat_n(0.0f32, 1000));

        let mut received = Vec::new();
        let mut crc_bad = 0usize;
        let mut frame_idx = 0usize;
        for chunk in stream.chunks(256) {
            let out = rx.process_samples(chunk);
            for f in out.frames {
                if !f.crc_ok {
                    crc_bad += 1;
                    if crc_bad <= 5 {
                        let first_diff = f
                            .payload
                            .iter()
                            .zip(expected[frame_idx].iter())
                            .position(|(a, b)| a != b);
                        println!(
                            "  BAD frame #{}: pattern={} first_diff_byte={:?}",
                            frame_idx,
                            frame_idx % 5,
                            first_diff
                        );
                    }
                }
                received.push(f);
                frame_idx += 1;
            }
        }
        println!(
            "V32_9600 100x576B burst: max_peak={:.4} clipped={}/100 received={}/100 crc_bad={}",
            max_peak,
            clipped_frames,
            received.len(),
            crc_bad
        );
        assert_eq!(received.len(), expected.len(), "missed frames");
        assert_eq!(crc_bad, 0, "CRC errors on clean back-to-back V32 9600 frames");
    }

    #[test]
    fn vx1_cross32_all_tiers_and_100x576b_burst() {
        let payload = b"V.X1 HyperBand v1.0 wideband 32-Cross QAM payload verification!".to_vec();
        for tier in Vx1Tier::ALL {
            let prof = QamProfile::for_vx1_tier(tier);
            let mut tx = QamModulator::new(prof.clone());
            let mut rx = QamDemodulator::new(prof);
            tx.carrier_phase = 1.73;

            let raw = tx.modulate_frame(FLAG_IPV4, &payload);
            // Apply 100 ppm clock drift + fractional timing offset.
            let ratio = 1.0 + 100e-6;
            let drifted_len = ((raw.len() - 1) as f64 / ratio) as usize;
            let mut sig = vec![0.0f32; 37];
            for i in 0..drifted_len {
                let src = i as f64 * ratio;
                let idx = src as usize;
                let frac = (src - idx as f64) as f32;
                let s0 = raw[idx.min(raw.len() - 1)];
                let s1 = raw[(idx + 1).min(raw.len() - 1)];
                sig.push(s0 + (s1 - s0) * frac);
            }
            sig.extend(std::iter::repeat_n(0.0f32, 320));
            add_awgn(&mut sig, 28.0, 0x7100 + tier.bitrate_bps() as u64);

            let out = rx.process_samples(&sig);
            let avg_evm = out.constellation_points.iter().map(|p| p.evm).sum::<f32>()
                / out.constellation_points.len().max(1) as f32;
            println!(
                "VX1 {} ({} bps): frames={} crc_ok={} avg_evm={:.4}",
                tier.code(),
                tier.bitrate_bps(),
                out.frames.len(),
                out.frames.first().map(|f| f.crc_ok).unwrap_or(false),
                avg_evm
            );
            assert_eq!(out.frames.len(), 1, "{:?} failed to lock", tier);
            assert!(out.frames[0].crc_ok, "{:?} CRC failed", tier);
            assert_eq!(out.frames[0].payload, payload);
        }

        // Back-to-back 100 x 576 B stress burst at full 80,000 bps (VX1-T4 16 kBd 32-Cross QAM).
        let prof = QamProfile::for_vx1_tier(Vx1Tier::T4Turbo80k);
        let mut tx = QamModulator::new(prof.clone());
        let mut rx = QamDemodulator::new(prof);
        let mut rng = StdRng::seed_from_u64(0xBEEF_3280);

        let mut stream = vec![0.0f32; 96];
        let mut expected = Vec::new();
        for idx in 0..100 {
            let mut pkt = vec![0u8; 576];
            match idx % 4 {
                0 => pkt.fill(0x00),
                1 => pkt.fill(0xFF),
                2 => {
                    for (j, b) in pkt.iter_mut().enumerate() {
                        *b = if j % 2 == 0 { 0x55 } else { 0xAA };
                    }
                }
                _ => rng.fill(&mut pkt[..]),
            }
            let pcm = tx.modulate_frame(FLAG_IPV4, &pkt);
            stream.extend_from_slice(&pcm);
            stream.extend(std::iter::repeat_n(0.0f32, 240));
            expected.push(pkt);
        }
        stream.extend(std::iter::repeat_n(0.0f32, 600));

        let mut received = 0usize;
        let mut crc_bad = 0usize;
        let mut evm_sum = 0.0f32;
        let mut evm_cnt = 0usize;
        for chunk in stream.chunks(256) {
            let out = rx.process_samples(chunk);
            for p in &out.constellation_points {
                evm_sum += p.evm;
                evm_cnt += 1;
            }
            for f in out.frames {
                if !f.crc_ok || f.payload != expected[received] {
                    crc_bad += 1;
                }
                received += 1;
            }
        }
        let avg_evm = evm_sum / evm_cnt.max(1) as f32;
        println!(
            "VX1-T4 80kbps 100x576B burst: received={}/100 crc_bad={} avg_evm={:.4}",
            received, crc_bad, avg_evm
        );
        assert_eq!(received, 100, "missed VX1-T4 frames");
        assert_eq!(crc_bad, 0, "CRC errors on 80kbps 32-Cross QAM burst");
        assert!(avg_evm < 0.06, "clean 32-QAM EVM too high: {:.4}", avg_evm);
    }

    #[test]
    fn vx1_80k_survives_44100hz_resampling_and_20khz_brickwall() {
        use crate::dsp::rrc::design_lowpass_fir;

        let prof = QamProfile::for_vx1_tier(Vx1Tier::T4Turbo80k);
        let mut tx = QamModulator::new(prof.clone());
        let mut rx = QamDemodulator::new(prof);

        let mut rng = StdRng::seed_from_u64(0x44100);
        let mut payload = vec![0u8; 576];
        rng.fill(&mut payload[..]);

        let mut tx_48k = vec![0.0f32; 128];
        tx_48k.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload));
        tx_48k.extend(std::iter::repeat_n(0.0f32, 480));

        // Model a real 44,100 Hz PC audio interface: 20.1 kHz anti-aliasing LPF -> 44.1 kHz -> 48 kHz.
        let aa_lpf = design_lowpass_fir(20_100.0, 48_000.0, 129);
        let mut filtered = vec![0.0f32; tx_48k.len()];
        let half = aa_lpf.len() / 2;
        for i in 0..tx_48k.len() {
            let mut acc = 0.0f32;
            for (k, &h) in aa_lpf.iter().enumerate() {
                let idx = i as isize + k as isize - half as isize;
                if idx >= 0 && (idx as usize) < tx_48k.len() {
                    acc += tx_48k[idx as usize] * h;
                }
            }
            filtered[i] = acc;
        }

        // Windowed-sinc (16-tap Lanczos) resample 48,000 Hz -> 44,100 Hz -> 48,000 Hz.
        fn lanczos_resample(input: &[f32], src_sr: f64, dst_sr: f64) -> Vec<f32> {
            let out_len = ((input.len() as f64) * dst_sr / src_sr).floor() as usize;
            let mut out = Vec::with_capacity(out_len);
            let a = 8isize;
            for i in 0..out_len {
                let pos = (i as f64) * src_sr / dst_sr;
                let center = pos.floor() as isize;
                let mut sum = 0.0f64;
                let mut wsum = 0.0f64;
                for k in (center - a + 1)..=(center + a) {
                    if k < 0 || (k as usize) >= input.len() {
                        continue;
                    }
                    let d = pos - k as f64;
                    let w = if d.abs() < 1e-9 {
                        1.0
                    } else if d.abs() < a as f64 {
                        let px = std::f64::consts::PI * d;
                        (px.sin() / px) * ((px / a as f64).sin() / (px / a as f64))
                    } else {
                        0.0
                    };
                    sum += input[k as usize] as f64 * w;
                    wsum += w;
                }
                out.push((sum / wsum.max(1e-12)) as f32);
            }
            out
        }

        let pcm_44100 = lanczos_resample(&filtered, 48_000.0, 44_100.0);
        let mut back_48k = lanczos_resample(&pcm_44100, 44_100.0, 48_000.0);
        back_48k.extend(std::iter::repeat_n(0.0f32, 320));

        let out = rx.process_samples(&back_48k);
        let avg_evm = out.constellation_points.iter().map(|p| p.evm).sum::<f32>()
            / out.constellation_points.len().max(1) as f32;
        println!(
            "VX1-T4 80kbps via 44.1kHz resampling + 20.1kHz LPF: frames={} crc_ok={} avg_evm={:.4}",
            out.frames.len(),
            out.frames.first().map(|f| f.crc_ok).unwrap_or(false),
            avg_evm
        );
        assert_eq!(out.frames.len(), 1, "failed to lock after 44.1kHz roundtrip");
        assert!(out.frames[0].crc_ok, "CRC failed after 44.1kHz roundtrip");
        assert_eq!(out.frames[0].payload, payload);
    }
}
