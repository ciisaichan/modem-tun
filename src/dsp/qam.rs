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
            // 16,000 Bd x 5 b/sym = 80,000 bps; RF band 800..19,200 Hz (fits 44.1 kHz audio passband).
            Vx1Tier::T4Turbo80k => Self {
                preset: ModemPreset::Vx1HyperBand,
                scheme: QamScheme::Cross32,
                scrambler: ScramblerKind::ItuV29V32,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 16_000) as usize, // 3
                bits_per_symbol: 5,
                carrier_hz: 10_000.0,
                rrc_alpha: 0.15,
                rrc_half_span: 12,
            },
            // 12,000 Bd x 5 b/sym = 60,000 bps; RF band 1,100..14,900 Hz (avoids steep >15 kHz rolloff).
            Vx1Tier::T3HiFi60k => Self {
                preset: ModemPreset::Vx1HyperBand,
                scheme: QamScheme::Cross32,
                scrambler: ScramblerKind::ItuV29V32,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 12_000) as usize, // 4
                bits_per_symbol: 5,
                carrier_hz: 8_000.0,
                rrc_alpha: 0.15,
                rrc_half_span: 10,
            },
            // 8,000 Bd x 4 b/sym = 32,000 bps; RF band 1,400..10,600 Hz.
            Vx1Tier::T2Wide32k => Self {
                preset: ModemPreset::Vx1HyperBand,
                scheme: QamScheme::Square16,
                scrambler: ScramblerKind::ItuV29V32,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 8_000) as usize, // 6
                bits_per_symbol: 4,
                carrier_hz: 6_000.0,
                rrc_alpha: 0.15,
                rrc_half_span: 9,
            },
            // 8,000 Bd x 2 b/sym = 16,000 bps; RF band 1,400..10,600 Hz.
            Vx1Tier::T1Robust16k => Self {
                preset: ModemPreset::Vx1HyperBand,
                scheme: QamScheme::Dpsk4,
                scrambler: ScramblerKind::ItuV29V32,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 8_000) as usize, // 6
                bits_per_symbol: 2,
                carrier_hz: 6_000.0,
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

    /// True for wideband `V.X1 HyperBand` tiers (`8..16 kBd`) that use the extended 160-symbol
    /// training sequence and joint `T/2`-FFE + `T`-DFE Cholesky MMSE equalizer.
    #[inline]
    pub(crate) fn is_wideband_vx1(&self) -> bool {
        self.preset == ModemPreset::Vx1HyperBand && self.samples_per_symbol <= 6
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
    train_syms: Vec<(f32, f32)>,
    carrier_phase: f64,
}

impl QamModulator {
    pub fn new(profile: QamProfile) -> Self {
        let rrc = design_rrc(
            profile.samples_per_symbol,
            profile.rrc_alpha,
            profile.rrc_half_span,
        );
        let train_syms = build_eq_train_syms(&profile);
        Self {
            profile,
            rrc,
            train_syms,
            carrier_phase: 0.0,
        }
    }
}

impl ModemModulator for QamModulator {
    fn modulate_frame(&mut self, flags: u8, payload: &[u8]) -> Vec<f32> {
        let frame_bytes = encode_frame(flags, payload, self.profile.scrambler);
        let bps = self.profile.bits_per_symbol;
        let data_syms = (frame_bytes.len() * 8).div_ceil(bps);

        // Use at least `rrc_half_span + 2` zero guard symbols on both ends (and >= 12 for wideband
        // V.X1 so the +8-symbol FFE lookahead stays cleanly buffered on the final CRC symbols).
        let guard_syms = if self.profile.is_wideband_vx1() {
            (self.profile.rrc_half_span + 2).max(12)
        } else {
            self.profile.rrc_half_span + 2
        };

        let mut syms: Vec<(f32, f32)> = Vec::with_capacity(
            guard_syms * 2
                + CLOCK_WAKE_SYMS
                + SYNC_SIGNS.len()
                + self.train_syms.len()
                + data_syms,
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

        // Broadband pseudo-random QPSK training symbols (32 for legacy voiceband, 160 for V.X1).
        syms.extend_from_slice(&self.train_syms);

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
        // Wideband V.X1 backs off slightly to match V.X2's linear analog headroom (preventing
        // ADC clipping on hot real-world headphone/recorder loops).
        let (base_gain, peak_cap) = if self.profile.preset == ModemPreset::Vx1HyperBand {
            (0.34f32, 0.72f32)
        } else {
            (0.46f32, 0.92f32)
        };
        let tx_gain = base_gain * (sps as f32).sqrt();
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
        // Linearly back off gain if a high-PAPR QAM sequence ever exceeds `peak_cap` (never hard-clip!).
        if peak > peak_cap {
            let scale = peak_cap / peak;
            for s in &mut out {
                *s *= scale;
            }
        }
        out
    }
}

/// Half-length of the legacy 9-tap symbol-spaced complex NLMS equalizer (`-4..=+4` symbols).
const LEGACY_EQ_HALF: usize = 4;
const LEGACY_EQ_TAPS: usize = 2 * LEGACY_EQ_HALF + 1;

/// Wideband `V.X1 HyperBand` equalizer parameters:
/// - 160-symbol broadband Galois-LFSR QPSK training sequence (~10 ms at 16 kBd, ~13.3 ms at 12 kBd)
/// - 25-tap `T/2` fractionally-spaced FFE (`-4.0..+8.0` symbols in `0.5`-sym steps)
/// - 24-tap `T` symbol-spaced DFE (`+1..+24` symbols -> `+72` samples / `1.5 ms` at 16 kBd, `+96` / `2.0 ms` at 12 kBd)
const VX1_EQ_TRAIN_LEN: usize = 160;
const VX1_FFE_PRE: usize = 8; // -4.0 symbols
const VX1_FFE_POST: usize = 16; // +8.0 symbols
const VX1_FFE_TAPS: usize = VX1_FFE_PRE + 1 + VX1_FFE_POST; // 25 taps
const VX1_DFE_TAPS: usize = 24;

/// 32-symbol broadband pseudo-random QPSK equalizer training sequence (V.29 Segment 3 style)
/// used by legacy voiceband ITU-T standards (`V.22`, `V.22bis`, `V.29`, `V.32`, `VX1-VB`).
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

/// Build the deterministic broadband QPSK equalizer training sequence for `profile`.
fn build_eq_train_syms(profile: &QamProfile) -> Vec<(f32, f32)> {
    if !profile.is_wideband_vx1() {
        return EQ_TRAIN_SYMS.to_vec();
    }
    // 16-bit maximal-length Galois LFSR (`x^16 + x^14 + x^13 + x^11 + 1`) generating 160
    // spectrally white constant-modulus QPSK symbols for exact 49-tap MMSE joint FFE+DFE training.
    let mut lfsr = 0xACE1u16;
    let mut next_bit = || {
        let lsb = lfsr & 1;
        lfsr >>= 1;
        if lsb != 0 {
            lfsr ^= 0xB400;
        }
        lsb
    };
    let mut syms = Vec::with_capacity(VX1_EQ_TRAIN_LEN);
    for _ in 0..VX1_EQ_TRAIN_LEN {
        let bi = next_bit();
        let bq = next_bit();
        let si = if bi == 0 { INV_SQRT2 } else { -INV_SQRT2 };
        let sq = if bq == 0 { INV_SQRT2 } else { -INV_SQRT2 };
        syms.push((si, sq));
    }
    syms
}

/// Build a 64-phase 8-tap Hamming-windowed sinc fractional-delay interpolation LUT (`< 0.03%`
/// amplitude droop up to `0.42 * Fs`, critical for `V.X1` `T/2`-spaced sampling at `sps = 3`).
fn build_sinc8_lut() -> [[f32; 8]; 65] {
    let mut lut = [[0.0f32; 8]; 65];
    for (p, row) in lut.iter_mut().enumerate() {
        let t = p as f64 / 64.0;
        let mut sum = 0.0f64;
        for (k, slot) in row.iter_mut().enumerate() {
            // Tap offsets `m = -3..=+4` around `idx = floor(pos)`, so `d = t - m`.
            let m = k as f64 - 3.0;
            let d = t - m;
            let sinc = if d.abs() < 1e-9 {
                1.0
            } else {
                let x = std::f64::consts::PI * d;
                x.sin() / x
            };
            // Hamming window spanning `[-4.0, +4.0]` around `d = 0`.
            let win = 0.54 + 0.46 * (std::f64::consts::PI * d / 4.0).cos();
            let w = sinc * win;
            *slot = w as f32;
            sum += w;
        }
        let inv = (1.0 / sum.max(1e-12)) as f32;
        for v in row.iter_mut() {
            *v *= inv;
        }
    }
    lut
}

/// Unified adaptive equalizer supporting both:
/// - Legacy 9-tap `T`-spaced complex NLMS FFE (`V.22`, `V.22bis`, `V.29`, `V.32`, `VX1-VB`)
/// - Wideband `V.X1` 25-tap `T/2`-spaced FFE + 24-tap `T`-spaced DFE trained via exact
///   Complex Cholesky MMSE inversion (cancels passband rolloff, group delay, and up to `2 ms` of echoes).
#[derive(Clone)]
struct QamEqualizer {
    ffe_taps: usize,
    ffe_pre: usize,
    ffe_step_syms: f64,
    dfe_taps: usize,
    ffe_re: Vec<f32>,
    ffe_im: Vec<f32>,
    dfe_re: Vec<f32>,
    dfe_im: Vec<f32>,
    /// Most recent decided ideal symbols `[c[n-1], c[n-2], ..., c[n-dfe_taps]]`.
    dfe_hist: Vec<(f32, f32)>,
}

impl QamEqualizer {
    fn identity(wideband_vx1: bool) -> Self {
        if wideband_vx1 {
            let mut ffe_re = vec![0.0f32; VX1_FFE_TAPS];
            ffe_re[VX1_FFE_PRE] = 1.0;
            Self {
                ffe_taps: VX1_FFE_TAPS,
                ffe_pre: VX1_FFE_PRE,
                ffe_step_syms: 0.5,
                dfe_taps: VX1_DFE_TAPS,
                ffe_re,
                ffe_im: vec![0.0f32; VX1_FFE_TAPS],
                dfe_re: vec![0.0f32; VX1_DFE_TAPS],
                dfe_im: vec![0.0f32; VX1_DFE_TAPS],
                dfe_hist: vec![(0.0, 0.0); VX1_DFE_TAPS],
            }
        } else {
            let mut ffe_re = vec![0.0f32; LEGACY_EQ_TAPS];
            ffe_re[LEGACY_EQ_HALF] = 1.0;
            Self {
                ffe_taps: LEGACY_EQ_TAPS,
                ffe_pre: LEGACY_EQ_HALF,
                ffe_step_syms: 1.0,
                dfe_taps: 0,
                ffe_re,
                ffe_im: vec![0.0f32; LEGACY_EQ_TAPS],
                dfe_re: Vec::new(),
                dfe_im: Vec::new(),
                dfe_hist: Vec::new(),
            }
        }
    }

    #[inline]
    fn post_span_syms(&self) -> usize {
        let post_taps = self.ffe_taps.saturating_sub(self.ffe_pre + 1);
        ((post_taps as f64) * self.ffe_step_syms).ceil() as usize
    }

    #[inline]
    fn pre_span_syms(&self) -> usize {
        ((self.ffe_pre as f64) * self.ffe_step_syms).ceil() as usize
    }

    #[inline]
    fn push_dfe_decision(&mut self, c: (f32, f32)) {
        if self.dfe_taps > 0 {
            self.dfe_hist.rotate_right(1);
            self.dfe_hist[0] = c;
        }
    }
}

/// Solve Hermitian positive-definite linear system `R * c = p` (`n x n` complex `f64`) via exact
/// Complex Cholesky factorization `R = L * L^H`, returning `w = conj(c)` so `w^T u = c^H u`.
fn solve_hermitian_cholesky(
    n: usize,
    r_re: &[f64],
    r_im: &[f64],
    p_re: &[f64],
    p_im: &[f64],
) -> Option<(Vec<f32>, Vec<f32>)> {
    let mut l_re = vec![0.0f64; n * n];
    let mut l_im = vec![0.0f64; n * n];

    for j in 0..n {
        let mut diag = r_re[j * n + j];
        for k in 0..j {
            let lr = l_re[j * n + k];
            let li = l_im[j * n + k];
            diag -= lr * lr + li * li;
        }
        if !diag.is_finite() || diag <= 1e-12 {
            return None;
        }
        let d = diag.sqrt();
        l_re[j * n + j] = d;
        let inv_d = 1.0 / d;

        for i in (j + 1)..n {
            let mut sr = r_re[i * n + j];
            let mut si = r_im[i * n + j];
            for k in 0..j {
                let air = l_re[i * n + k];
                let aii = l_im[i * n + k];
                let bjr = l_re[j * n + k];
                let bji = l_im[j * n + k];
                // L[i,k] * conj(L[j,k])
                sr -= air * bjr + aii * bji;
                si -= aii * bjr - air * bji;
            }
            l_re[i * n + j] = sr * inv_d;
            l_im[i * n + j] = si * inv_d;
        }
    }

    // Forward solve: L * z = p.
    let mut z_re = vec![0.0f64; n];
    let mut z_im = vec![0.0f64; n];
    for i in 0..n {
        let mut sr = p_re[i];
        let mut si = p_im[i];
        for k in 0..i {
            let lr = l_re[i * n + k];
            let li = l_im[i * n + k];
            sr -= lr * z_re[k] - li * z_im[k];
            si -= lr * z_im[k] + li * z_re[k];
        }
        let inv_d = 1.0 / l_re[i * n + i];
        z_re[i] = sr * inv_d;
        z_im[i] = si * inv_d;
    }

    // Backward solve: L^H * c = z.
    let mut c_re = vec![0.0f64; n];
    let mut c_im = vec![0.0f64; n];
    for i in (0..n).rev() {
        let mut sr = z_re[i];
        let mut si = z_im[i];
        for k in (i + 1)..n {
            let hr = l_re[k * n + i];
            let hi = -l_im[k * n + i];
            sr -= hr * c_re[k] - hi * c_im[k];
            si -= hr * c_im[k] + hi * c_re[k];
        }
        let inv_d = 1.0 / l_re[i * n + i];
        c_re[i] = sr * inv_d;
        c_im[i] = si * inv_d;
    }

    // Return `w = conj(c)` so `sum_i w[i] * u[i] = c^H u`.
    let w_re: Vec<f32> = c_re.iter().map(|&v| v as f32).collect();
    let w_im: Vec<f32> = c_im.iter().map(|&v| -v as f32).collect();
    Some((w_re, w_im))
}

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
        eq: QamEqualizer,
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
        eq: QamEqualizer,
        prev_phase_state: u8,
        prev_y: (f32, f32),
        prev_c: (f32, f32),
        bits: Vec<u8>,
    },
}

/// Coherent/differential passband QAM & DPSK demodulator with RRC matched filter,
/// adaptive FFE/DFE equalizer, 2nd-order Costas PLL, and Mueller-Müller timing recovery.
pub struct QamDemodulator {
    profile: QamProfile,
    lo_phase: f64,
    lo_dphi: f64,
    rrc: Vec<f32>,
    train_syms: Vec<(f32, f32)>,
    sinc_lut: [[f32; 8]; 65],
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
        let train_syms = build_eq_train_syms(&profile);
        let sinc_lut = build_sinc8_lut();
        let taps = rrc.len();
        let search_step = if profile.samples_per_symbol >= 60 { 2 } else { 1 };
        let sr = profile.sample_rate as f64;

        Self {
            lo_dphi: TAU * (profile.carrier_hz as f64) / sr,
            profile,
            lo_phase: 0.0,
            rrc,
            train_syms,
            sinc_lut,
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

    /// 8-tap 64-phase Hamming-windowed sinc interpolation of complex baseband at fractional `pos`.
    ///
    /// Maintains `< 0.03%` flatness across the full `±9.2 kHz` baseband of `V.X1` (`sps = 3`),
    /// eliminating fractional-phase droop in the `T/2`-spaced FFE.
    #[inline]
    fn sample_bb(&self, pos: f64) -> (f32, f32) {
        let last = self.bb_re.len() - 1;
        let idx = pos.floor().max(0.0) as usize;
        let t = (pos - idx as f64).clamp(0.0, 1.0);
        let pf = t * 64.0;
        let p0 = (pf.floor() as usize).min(63);
        let frac = (pf - p0 as f64) as f32;
        let w0 = &self.sinc_lut[p0];
        let w1 = &self.sinc_lut[p0 + 1];

        let mut re = 0.0f32;
        let mut im = 0.0f32;
        if idx >= 3 && idx + 4 <= last {
            let base = idx - 3;
            for k in 0..8 {
                let w = w0[k] + (w1[k] - w0[k]) * frac;
                re += self.bb_re[base + k] * w;
                im += self.bb_im[base + k] * w;
            }
        } else {
            for k in 0..8 {
                let w = w0[k] + (w1[k] - w0[k]) * frac;
                let si = (idx as isize + k as isize - 3).clamp(0, last as isize) as usize;
                re += self.bb_re[si] * w;
                im += self.bb_im[si] * w;
            }
        }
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

    /// Estimate initial carrier frequency offset (`rad/symbol`) across all known preamble symbols
    /// (`16 sync + train_syms`: 48 legacy, 176 V.X1) so the Costas PLL starts frequency-locked.
    fn estimate_initial_freq_offset(&self, sync_end_pos: f64) -> f64 {
        let sps = self.profile.samples_per_symbol as f64;
        let sync_len = SYNC_SIGNS.len() as isize;
        let mut train_targets: Vec<(f32, f32)> =
            Vec::with_capacity(SYNC_SIGNS.len() + self.train_syms.len());
        for &sgn in &SYNC_SIGNS {
            train_targets.push((sgn * INV_SQRT2, sgn * INV_SQRT2));
        }
        train_targets.extend_from_slice(&self.train_syms);

        let half = train_targets.len() / 2;
        let mut c1_re = 0.0f64;
        let mut c1_im = 0.0f64;
        let mut c2_re = 0.0f64;
        let mut c2_im = 0.0f64;

        for (k, &(di, dq)) in train_targets.iter().enumerate() {
            let offset_syms = k as isize - (sync_len - 1);
            let pos = sync_end_pos + (offset_syms as f64) * sps;
            if pos < 4.0 || (pos.ceil() as usize) + 5 >= self.bb_re.len() {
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

    /// Train the channel equalizer over the known preamble (`SYNC_SIGNS + train_syms`):
    /// - For wideband `V.X1`: exact Complex Cholesky MMSE joint 25-tap `T/2`-FFE + 24-tap `T`-DFE
    ///   trained on the 144 clean interior equations, followed by unbiased MMSE gain de-biasing
    ///   and post-equalization residual carrier frequency/phase refinement.
    /// - For legacy ITU-T voiceband presets: proven 9-tap `T`-spaced complex NLMS equalizer.
    ///
    /// Returns `(equalizer, header_phase_corr_rad, freq_corr_rad_per_sym)`.
    fn train_equalizer(
        &self,
        sync_end_pos: f64,
        phase_hat: f64,
        freq_hat: f64,
        gain_hat: f32,
    ) -> (QamEqualizer, f64, f64) {
        let wideband = self.profile.is_wideband_vx1();
        let mut eq = QamEqualizer::identity(wideband);
        let sps = self.profile.samples_per_symbol as f64;
        let inv_g = 1.0 / gain_hat.max(1e-5);
        let sync_len = SYNC_SIGNS.len() as isize;

        let mut train_targets: Vec<(f32, f32)> =
            Vec::with_capacity(SYNC_SIGNS.len() + self.train_syms.len());
        for &sgn in &SYNC_SIGNS {
            train_targets.push((sgn * INV_SQRT2, sgn * INV_SQRT2));
        }
        train_targets.extend_from_slice(&self.train_syms);

        if wideband {
            let n_ffe = eq.ffe_taps;
            let n_dfe = eq.dfe_taps;
            let l_tot = n_ffe + n_dfe;
            let post_syms = eq.post_span_syms();
            let pre_syms = eq.pre_span_syms();

            // Clean interior training indices `k` where all 24 past DFE symbols (`k-24..k-1`)
            // and all 25 FFE taps (`k-4.0..k+8.0`) lie strictly inside known training symbols.
            let k_start = n_dfe.max(pre_syms);
            let k_end = train_targets.len().saturating_sub(post_syms);

            let mut r_re = vec![0.0f64; l_tot * l_tot];
            let mut r_im = vec![0.0f64; l_tot * l_tot];
            let mut p_re = vec![0.0f64; l_tot];
            let mut p_im = vec![0.0f64; l_tot];
            let mut u_re = vec![0.0f64; l_tot];
            let mut u_im = vec![0.0f64; l_tot];
            let mut n_eq = 0usize;

            for k in k_start..k_end {
                let (di, dq) = train_targets[k];
                let offset_syms = k as isize - (sync_len - 1);
                let sym_pos = sync_end_pos + (offset_syms as f64) * sps;
                let min_tap = sym_pos - (eq.ffe_pre as f64) * eq.ffe_step_syms * sps;
                let max_tap = sym_pos + (n_ffe - 1 - eq.ffe_pre) as f64 * eq.ffe_step_syms * sps;
                if min_tap < 4.0 || (max_tap.ceil() as usize) + 5 >= self.bb_re.len() {
                    continue;
                }

                let local_phase = phase_hat + (offset_syms as f64) * freq_hat;
                let cos_p = (-local_phase).cos() as f32;
                let sin_p = (-local_phase).sin() as f32;

                // Feedforward `T/2`-spaced taps (`-4.0 .. +8.0` symbols).
                for m in 0..n_ffe {
                    let tap_pos =
                        sym_pos + (m as isize - eq.ffe_pre as isize) as f64 * eq.ffe_step_syms * sps;
                    let (zi, zq) = self.sample_bb(tap_pos);
                    u_re[m] = ((zi * cos_p - zq * sin_p) * inv_g) as f64;
                    u_im[m] = ((zi * sin_p + zq * cos_p) * inv_g) as f64;
                }
                // Decision-feedback `T`-spaced taps (`d[k-1] .. d[k-24]`).
                for j in 0..n_dfe {
                    let (pi, pq) = train_targets[k - 1 - j];
                    u_re[n_ffe + j] = pi as f64;
                    u_im[n_ffe + j] = pq as f64;
                }

                // Accumulate lower triangle of Hermitian `R += u * u^H` and `p += u * conj(d)`.
                let dr = di as f64;
                let di_f = dq as f64;
                for i in 0..l_tot {
                    let ur_i = u_re[i];
                    let ui_i = u_im[i];
                    p_re[i] += ur_i * dr + ui_i * di_f;
                    p_im[i] += ui_i * dr - ur_i * di_f;
                    let row = i * l_tot;
                    for j in 0..=i {
                        let ur_j = u_re[j];
                        let ui_j = u_im[j];
                        r_re[row + j] += ur_i * ur_j + ui_i * ui_j;
                        r_im[row + j] += ui_i * ur_j - ur_i * ui_j;
                    }
                }
                n_eq += 1;
            }

            if n_eq >= l_tot {
                // Mirror upper triangle & apply calibrated diagonal ridge loading (prevents noise
                // blow-up in deep rolloff notches while keeping <0.2% passband bias).
                let mut ffe_diag_sum = 0.0f64;
                for i in 0..n_ffe {
                    ffe_diag_sum += r_re[i * l_tot + i];
                }
                let mean_ffe_diag = (ffe_diag_sum / n_ffe as f64).max(1.0);
                let lambda_ffe = (0.0018 * mean_ffe_diag).max(1e-4);
                let lambda_dfe = (0.0004 * n_eq as f64).max(1e-4);

                for i in 0..l_tot {
                    r_re[i * l_tot + i] += if i < n_ffe { lambda_ffe } else { lambda_dfe };
                    r_im[i * l_tot + i] = 0.0;
                    for j in 0..i {
                        r_re[j * l_tot + i] = r_re[i * l_tot + j];
                        r_im[j * l_tot + i] = -r_im[i * l_tot + j];
                    }
                }

                if let Some((w_re, w_im)) =
                    solve_hermitian_cholesky(l_tot, &r_re, &r_im, &p_re, &p_im)
                {
                    eq.ffe_re.copy_from_slice(&w_re[..n_ffe]);
                    eq.ffe_im.copy_from_slice(&w_im[..n_ffe]);
                    eq.dfe_re.copy_from_slice(&w_re[n_ffe..]);
                    eq.dfe_im.copy_from_slice(&w_im[n_ffe..]);
                }
            }

            // Post-equalization unbiased MMSE gain scaling & fine residual CFO/phase refinement
            // over the clean interior training equations (eliminates initial header EVM transient!).
            let k_mid_idx = (k_start + k_end) / 2;
            let mut c1_re = 0.0f64;
            let mut c1_im = 0.0f64;
            let mut c2_re = 0.0f64;
            let mut c2_im = 0.0f64;
            let mut m1_sum = 0.0f64;
            let mut m1_cnt = 0usize;
            let mut m2_sum = 0.0f64;
            let mut m2_cnt = 0usize;
            let mut gain_num = 0.0f64;
            let mut gain_den = 0.0f64;

            for k in k_start..k_end {
                let (di, dq) = train_targets[k];
                let offset_syms = k as isize - (sync_len - 1);
                let sym_pos = sync_end_pos + (offset_syms as f64) * sps;
                let min_tap = sym_pos - (eq.ffe_pre as f64) * eq.ffe_step_syms * sps;
                let max_tap = sym_pos + (n_ffe - 1 - eq.ffe_pre) as f64 * eq.ffe_step_syms * sps;
                if min_tap < 4.0 || (max_tap.ceil() as usize) + 5 >= self.bb_re.len() {
                    continue;
                }
                let local_phase = phase_hat + (offset_syms as f64) * freq_hat;
                let cos_p = (-local_phase).cos() as f32;
                let sin_p = (-local_phase).sin() as f32;

                let mut yi = 0.0f32;
                let mut yq = 0.0f32;
                for m in 0..n_ffe {
                    let tap_pos =
                        sym_pos + (m as isize - eq.ffe_pre as isize) as f64 * eq.ffe_step_syms * sps;
                    let (zi, zq) = self.sample_bb(tap_pos);
                    let ri = (zi * cos_p - zq * sin_p) * inv_g;
                    let rq = (zi * sin_p + zq * cos_p) * inv_g;
                    yi += eq.ffe_re[m] * ri - eq.ffe_im[m] * rq;
                    yq += eq.ffe_re[m] * rq + eq.ffe_im[m] * ri;
                }
                for j in 0..n_dfe {
                    let (pi, pq) = train_targets[k - 1 - j];
                    yi += eq.dfe_re[j] * pi - eq.dfe_im[j] * pq;
                    yq += eq.dfe_re[j] * pq + eq.dfe_im[j] * pi;
                }
                // z_k = y[k] * conj(d[k])
                let zr = yi as f64 * di as f64 + yq as f64 * dq as f64;
                let zi = yq as f64 * di as f64 - yi as f64 * dq as f64;
                gain_num += zr;
                gain_den += (di * di + dq * dq) as f64;
                if k < k_mid_idx {
                    c1_re += zr;
                    c1_im += zi;
                    m1_sum += k as f64;
                    m1_cnt += 1;
                } else {
                    c2_re += zr;
                    c2_im += zi;
                    m2_sum += k as f64;
                    m2_cnt += 1;
                }
            }

            // Unbiased MMSE normalization (`y / alpha`) removes ridge-regularization radial shrinkage.
            if gain_den > 1.0 {
                let alpha = (gain_num / gain_den).clamp(0.85, 1.15) as f32;
                let inv_alpha = 1.0 / alpha;
                for v in &mut eq.ffe_re {
                    *v *= inv_alpha;
                }
                for v in &mut eq.ffe_im {
                    *v *= inv_alpha;
                }
                for v in &mut eq.dfe_re {
                    *v *= inv_alpha;
                }
                for v in &mut eq.dfe_im {
                    *v *= inv_alpha;
                }
            }

            let mut freq_corr = 0.0f64;
            let mut hdr_phase_corr = 0.0f64;
            if m1_cnt >= 16 && m2_cnt >= 16 {
                let ph1 = c1_im.atan2(c1_re);
                let ph2 = c2_im.atan2(c2_re);
                let mut dph = ph2 - ph1;
                while dph > std::f64::consts::PI {
                    dph -= TAU;
                }
                while dph < -std::f64::consts::PI {
                    dph += TAU;
                }
                let m1 = m1_sum / m1_cnt as f64;
                let m2 = m2_sum / m2_cnt as f64;
                let span = (m2 - m1).max(1.0);
                freq_corr = (dph / span).clamp(-0.008, 0.008);
                let k_mid = 0.5 * (m1 + m2);
                let k_hdr = train_targets.len() as f64;
                let mean_ph = (c1_im + c2_im).atan2(c1_re + c2_re);
                hdr_phase_corr = mean_ph + (k_hdr - k_mid) * freq_corr;
            }

            // Seed DFE shift register with the exact last 24 known training symbols so symbol 0
            // of the frame header starts with zero transient!
            for j in 0..n_dfe {
                eq.dfe_hist[j] = train_targets[train_targets.len() - 1 - j];
            }
            return (eq, hdr_phase_corr, freq_corr);
        }

        // Legacy voiceband 9-tap symbol-spaced complex NLMS trainer.
        let mu = 0.18f32;
        let mut x_re = [0.0f32; LEGACY_EQ_TAPS];
        let mut x_im = [0.0f32; LEGACY_EQ_TAPS];
        for _pass in 0..40 {
            for (k, &(di, dq)) in train_targets.iter().enumerate() {
                let offset_syms = k as isize - (sync_len - 1);
                let sym_pos = sync_end_pos + (offset_syms as f64) * sps;
                if sym_pos < (LEGACY_EQ_HALF as f64) * sps + 4.0 {
                    continue;
                }
                let local_phase = phase_hat + (offset_syms as f64) * freq_hat;
                let cos_p = (-local_phase).cos() as f32;
                let sin_p = (-local_phase).sin() as f32;

                let mut x_pow = 0.0f32;
                for m in 0..LEGACY_EQ_TAPS {
                    let tap_pos = sym_pos + (m as isize - LEGACY_EQ_HALF as isize) as f64 * sps;
                    if tap_pos >= 4.0 && (tap_pos.ceil() as usize) + 5 < self.bb_re.len() {
                        let (zi, zq) = self.sample_bb(tap_pos);
                        let ri = (zi * cos_p - zq * sin_p) * inv_g;
                        let rq = (zi * sin_p + zq * cos_p) * inv_g;
                        x_re[m] = ri;
                        x_im[m] = rq;
                        x_pow += ri * ri + rq * rq;
                    } else {
                        x_re[m] = 0.0;
                        x_im[m] = 0.0;
                    }
                }
                let mut yi = 0.0f32;
                let mut yq = 0.0f32;
                for m in 0..LEGACY_EQ_TAPS {
                    yi += eq.ffe_re[m] * x_re[m] - eq.ffe_im[m] * x_im[m];
                    yq += eq.ffe_re[m] * x_im[m] + eq.ffe_im[m] * x_re[m];
                }
                let ei = di - yi;
                let eq_err = dq - yq;
                let step = mu / (x_pow + 0.5);
                for m in 0..LEGACY_EQ_TAPS {
                    eq.ffe_re[m] += step * (ei * x_re[m] + eq_err * x_im[m]);
                    eq.ffe_im[m] += step * (eq_err * x_re[m] - ei * x_im[m]);
                }
            }
        }
        (eq, 0.0, 0.0)
    }

    /// Process one data symbol using adaptive FFE/DFE equalizer, 2nd-order Costas PLL,
    /// decision-directed baseband AGC, and zero-self-noise Mueller-Müller TED.
    #[allow(clippy::too_many_arguments)]
    fn step_tracking_symbol(
        &self,
        sample_pos: &mut f64,
        sps_est: &mut f64,
        phase_hat: &mut f64,
        freq_hat: &mut f64,
        gain_hat: &mut f32,
        eq: &mut QamEqualizer,
        prev_phase_state: &mut u8,
        prev_y: &mut (f32, f32),
        prev_c: &mut (f32, f32),
    ) -> (u8, ConstellationPoint) {
        let sps = self.profile.samples_per_symbol as f64;
        let inv_g = 1.0 / (*gain_hat).max(1e-5);
        let cos_p = (-*phase_hat).cos() as f32;
        let sin_p = (-*phase_hat).sin() as f32;

        // Collect FFE inputs around `sample_pos` and apply FFE + DFE.
        let n_ffe = eq.ffe_taps;
        let mut x_re = [0.0f32; VX1_FFE_TAPS];
        let mut x_im = [0.0f32; VX1_FFE_TAPS];
        let mut x_pow = 0.0f32;
        let mut yi = 0.0f32;
        let mut yq = 0.0f32;

        for m in 0..n_ffe {
            let tap_pos = (*sample_pos
                + (m as isize - eq.ffe_pre as isize) as f64 * eq.ffe_step_syms * *sps_est)
                .max(0.0);
            let (zi, zq) = self.sample_bb(tap_pos);
            let ri = (zi * cos_p - zq * sin_p) * inv_g;
            let rq = (zi * sin_p + zq * cos_p) * inv_g;
            x_re[m] = ri;
            x_im[m] = rq;
            x_pow += ri * ri + rq * rq;
            yi += eq.ffe_re[m] * ri - eq.ffe_im[m] * rq;
            yq += eq.ffe_re[m] * rq + eq.ffe_im[m] * ri;
        }

        let mut dfe_pow = 0.0f32;
        for j in 0..eq.dfe_taps {
            let (hi, hq) = eq.dfe_hist[j];
            dfe_pow += hi * hi + hq * hq;
            yi += eq.dfe_re[j] * hi - eq.dfe_im[j] * hq;
            yq += eq.dfe_re[j] * hq + eq.dfe_im[j] * hi;
        }

        let (sym_bits, next_phase_state, (ci, cq), pt) =
            self.decide_symbol(yi, yq, *prev_phase_state);
        *prev_phase_state = next_phase_state;

        let wideband_vx1 = self.profile.is_wideband_vx1();
        let (ffe_mu, dfe_mu, pll_kp, pll_ki, ted_kp, ted_ki, agc_kp) = if wideband_vx1 {
            match self.profile.scheme {
                QamScheme::Cross32 => (
                    0.0005f32, 0.0012f32, 0.028f64, 0.0006f64, 0.014f64, 0.00025f64, 0.020f32,
                ),
                _ => (
                    0.0008f32, 0.0016f32, 0.036f64, 0.0008f64, 0.018f64, 0.00035f64, 0.030f32,
                ),
            }
        } else {
            (0.004f32, 0.0f32, 0.045f64, 0.0012f64, 0.025f64, 0.0005f64, 0.045f32)
        };

        // Decision-directed equalizer tracking (outlier-guarded on wideband V.X1 so a noise spike
        // never perturbs the Cholesky MMSE solution or causes DFE tap walk).
        let ei = ci - yi;
        let eq_err = cq - yq;
        let adapt_eq = !wideband_vx1 || pt.evm < 0.35;
        if adapt_eq {
            let ffe_step = ffe_mu / (x_pow + 0.5);
            for m in 0..n_ffe {
                // Keep center tap anchored so FFE tracks ISI without fighting `gain_hat` or PLL.
                if m != eq.ffe_pre {
                    eq.ffe_re[m] =
                        (eq.ffe_re[m] + ffe_step * (ei * x_re[m] + eq_err * x_im[m])).clamp(-6.0, 6.0);
                    eq.ffe_im[m] =
                        (eq.ffe_im[m] + ffe_step * (eq_err * x_re[m] - ei * x_im[m])).clamp(-6.0, 6.0);
                }
            }
            if eq.dfe_taps > 0 && dfe_mu > 0.0 {
                let dfe_step = dfe_mu / (dfe_pow + 0.5);
                for j in 0..eq.dfe_taps {
                    let (hi, hq) = eq.dfe_hist[j];
                    eq.dfe_re[j] =
                        (eq.dfe_re[j] + dfe_step * (ei * hi + eq_err * hq)).clamp(-4.0, 4.0);
                    eq.dfe_im[j] =
                        (eq.dfe_im[j] + dfe_step * (eq_err * hi - ei * hq)).clamp(-4.0, 4.0);
                }
            }
        }

        // Advance DFE feedback history AFTER using `c[n-1..n-dfe_taps]` for symbol `n`!
        eq.push_dfe_decision((ci, cq));

        // 2nd-order decision-directed Costas carrier phase & frequency loop + ML-weighted radial AGC.
        let c_pow_exact = (ci * ci + cq * cq).max(1e-4);
        let loop_trust = !wideband_vx1 || pt.evm < 0.45;
        let phase_err = (((yq * ci - yi * cq) / c_pow_exact.max(0.15)) as f64).clamp(-0.5, 0.5);
        if loop_trust {
            *freq_hat = (*freq_hat + pll_ki * phase_err).clamp(-0.05, 0.05);
            *phase_hat += pll_kp * phase_err + *freq_hat;

            let amp_err = ((yi * ci + yq * cq) - c_pow_exact).clamp(-0.35, 0.35);
            *gain_hat = (*gain_hat * (1.0 + agc_kp * amp_err)).max(1e-5);
        } else {
            *phase_hat += *freq_hat;
        }

        // Decision-Directed Mueller-Müller Timing Error Detector (zero pattern self-noise on 16/32-QAM!).
        let mm_raw =
            ((prev_c.0 * yi + prev_c.1 * yq) - (ci * prev_y.0 + cq * prev_y.1)) as f64;
        let mm_norm = ((ci * ci + cq * cq + prev_c.0 * prev_c.0 + prev_c.1 * prev_c.1) as f64)
            .max(0.5);
        let e_mm = if loop_trust {
            (mm_raw / mm_norm).clamp(-0.8, 0.8)
        } else {
            0.0
        };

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
        let wideband_vx1 = self.profile.is_wideband_vx1();
        let eq_post_syms = if wideband_vx1 {
            ((VX1_FFE_POST as f64) * 0.5).ceil() as usize
        } else {
            LEGACY_EQ_HALF
        };
        let eq_pre_syms = if wideband_vx1 {
            ((VX1_FFE_PRE as f64) * 0.5).ceil() as usize
        } else {
            LEGACY_EQ_HALF
        };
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
                        // Wait until both the peak-pick window AND the full equalizer training
                        // sequence (plus FFE post-cursor lookahead + 8-tap sinc margin) are buffered!
                        let needed_end =
                            best_pos + (self.train_syms.len() + eq_post_syms + 2) * sps + 10;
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

                            // Estimate carrier frequency offset and train the FFE/DFE equalizer.
                            let gain_clean = ref_gain.max(1e-4);
                            let init_freq_coarse = self.estimate_initial_freq_offset(ref_pos_f);
                            let (eq, hdr_phase_corr, freq_corr) = self.train_equalizer(
                                ref_pos_f,
                                ref_phase,
                                init_freq_coarse,
                                gain_clean,
                            );

                            let advance_syms = self.train_syms.len() + 1;
                            let first_header_pos = ref_pos_f + (advance_syms * sps) as f64;
                            let first_header_phase =
                                ref_phase + (advance_syms as f64) * init_freq_coarse + hdr_phase_corr;
                            let init_freq = (init_freq_coarse + freq_corr).clamp(-0.05, 0.05);
                            let last_y = *self.train_syms.last().unwrap_or(&(INV_SQRT2, INV_SQRT2));
                            self.state = QamRxState::ReceivingHeader {
                                sample_pos: first_header_pos,
                                sps_est: sps as f64,
                                phase_hat: first_header_phase,
                                freq_hat: init_freq,
                                gain_hat: gain_clean,
                                eq,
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

                    let sync_thresh = if wideband_vx1 { 0.76 } else { 0.78 };
                    if avg_pwr >= self.squelch_power && norm_corr >= sync_thresh {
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
                    mut eq,
                    mut prev_phase_state,
                    mut prev_y,
                    mut prev_c,
                    mut bits,
                } => {
                    let lookahead = (eq.post_span_syms() + 1) * sps + 6;
                    if (sample_pos.ceil() as usize) + lookahead >= self.bb_re.len() {
                        self.state = QamRxState::ReceivingHeader {
                            sample_pos,
                            sps_est,
                            phase_hat,
                            freq_hat,
                            gain_hat,
                            eq,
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
                        &mut eq,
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
                                eq,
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
                            eq,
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
                    mut eq,
                    mut prev_phase_state,
                    mut prev_y,
                    mut prev_c,
                    mut bits,
                } => {
                    let lookahead = (eq.post_span_syms() + 1) * sps + 6;
                    if (sample_pos.ceil() as usize) + lookahead >= self.bb_re.len() {
                        self.state = QamRxState::ReceivingPayload {
                            header,
                            total_bytes,
                            sample_pos,
                            sps_est,
                            phase_hat,
                            freq_hat,
                            gain_hat,
                            eq,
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
                        &mut eq,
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
                            + self.train_syms.len()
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
                            eq,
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
        let keep_floor = match &self.state {
            QamRxState::Searching { pending_lock } => {
                let p = pending_lock.map(|(bp, _, _, _)| bp).unwrap_or(self.read_pos);
                p.saturating_sub(sync_span + (eq_pre_syms + 8) * sps + 8)
            }
            QamRxState::ReceivingHeader { sample_pos, eq, .. }
            | QamRxState::ReceivingPayload { sample_pos, eq, .. } => {
                (*sample_pos as usize).saturating_sub((eq.pre_span_syms() + 2) * sps + 8)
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
            channel_diag: None,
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

    #[test]
    fn vx1_t4_and_t3_survive_analog_headphone_recorder_multipath_and_sco() {
        // Measured physical impulse response of real External Headphones -> TASCAM DR Series
        // (resonant transducer/anti-aliasing dispersion -2..+8 + post-cursor echoes out to +63 samples).
        let ir_taps: &[(usize, f32)] = &[
            (0, 0.16),
            (1, 0.58),
            (2, 1.00),
            (3, 0.56),
            (4, -0.41),
            (5, -0.39),
            (6, 0.25),
            (7, 0.28),
            (10, 0.06),
            (35, -0.08),
            (36, -0.06),
            (43, -0.06),
            (48, -0.08),
            (49, -0.07),
            (52, -0.06),
            (53, -0.07),
            (64, -0.07),
            (65, -0.06),
        ];
        let ir_len = 66usize;
        let mut h = vec![0.0f32; ir_len];
        for &(idx, val) in ir_taps {
            h[idx] = val;
        }
        let h_norm = h.iter().map(|v| v * v).sum::<f32>().sqrt();
        for v in &mut h {
            *v /= h_norm;
        }

        let payload: Vec<u8> = (0..576).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
        for tier in [Vx1Tier::T4Turbo80k, Vx1Tier::T3HiFi60k] {
            let prof = QamProfile::for_vx1_tier(tier);
            let mut tx = QamModulator::new(prof.clone());
            let mut rx = QamDemodulator::new(prof);
            tx.carrier_phase = 0.85;

            let mut raw = vec![0.0f32; 128];
            raw.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload));
            raw.extend(std::iter::repeat_n(0.0f32, 480));

            // Convolve with measured dispersive hardware IR + apply 60 ppm SCO + 30 dB AWGN.
            let mut conv = vec![0.0f32; raw.len()];
            for i in 0..raw.len() {
                let mut acc = 0.0f32;
                for (k, &hk) in h.iter().enumerate() {
                    if i >= k {
                        acc += raw[i - k] * hk;
                    }
                }
                conv[i] = acc;
            }
            let ratio = 1.0 + 60e-6;
            let drifted_len = ((conv.len() - 1) as f64 / ratio) as usize;
            let mut sig = Vec::with_capacity(drifted_len);
            for i in 0..drifted_len {
                let src = i as f64 * ratio;
                let idx = src as usize;
                let frac = (src - idx as f64) as f32;
                sig.push(conv[idx] + (conv[idx + 1] - conv[idx]) * frac);
            }
            add_awgn(&mut sig, 30.0, 0xCAFE + tier.bitrate_bps() as u64);

            let out = rx.process_samples(&sig);
            let avg_evm = out.constellation_points.iter().map(|p| p.evm).sum::<f32>()
                / out.constellation_points.len().max(1) as f32;
            let max_evm = out
                .constellation_points
                .iter()
                .map(|p| p.evm)
                .fold(0.0f32, f32::max);
            println!(
                "VX1 {} over measured headphone->TASCAM IR + 60ppm + 30dB: frames={} crc_ok={} avg_evm={:.1}% max_evm={:.1}%",
                tier.code(),
                out.frames.len(),
                out.frames.first().map(|f| f.crc_ok).unwrap_or(false),
                avg_evm * 100.0,
                max_evm * 100.0,
            );
            assert_eq!(out.frames.len(), 1, "{:?} failed to lock on multipath IR", tier);
            assert!(out.frames[0].crc_ok, "{:?} CRC failed on multipath IR", tier);
            assert_eq!(out.frames[0].payload, payload);
            assert!(
                avg_evm < 0.14,
                "{:?} multipath EVM too high: {:.1}%",
                tier,
                avg_evm * 100.0
            );
        }
    }
}
