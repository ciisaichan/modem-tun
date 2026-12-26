//! ITU-T V.22 / V.22bis / V.29 / V.32 and V.X1 HyperBand QAM/DPSK profiles and exact
//! differential phase / constellation coordinate tables.

use crate::config::{ModemPreset, Vx1Tier};
use crate::dsp::scrambler::ScramblerKind;
use crate::dsp::SAMPLE_RATE;

use super::INV_SQRT2;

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
                // ITU-T V.32 §3.1: Calling modem uses GPC (1 + x^-18 + x^-23);
                // Answering modem (`use_high_band = true`) uses GPA (1 + x^-5 + x^-23).
                scrambler: if use_high_band {
                    ScramblerKind::ItuV32Answer
                } else {
                    ScramblerKind::ItuV29V32
                },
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
                // ITU-T V.32 §3.1: GPC (1 + x^-18 + x^-23) vs GPA (1 + x^-5 + x^-23).
                scrambler: if use_high_band {
                    ScramblerKind::ItuV32Answer
                } else {
                    ScramblerKind::ItuV29V32
                },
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
pub(super) fn v22_dibit_to_delta_q(dibit: u8) -> u8 {
    match dibit & 0b11 {
        0b00 => 1, // +90°
        0b01 => 0, //   0°
        0b11 => 3, // +270° (-90°)
        0b10 => 2, // +180°
        _ => 0,
    }
}

#[inline]
pub(super) fn v22_delta_q_to_dibit(dq: u8) -> u8 {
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
pub(super) fn rotate_quadrant(x: f32, y: f32, q: u8) -> (f32, f32) {
    match q & 0b11 {
        0 => (x, y),
        1 => (-y, x),
        2 => (-x, -y),
        _ => (y, -x),
    }
}

/// Normalized 4-point DPSK coordinate for quadrant `q` (`0..=3`), unit radius `1.0`.
#[inline]
pub(super) fn dpsk4_point(q: u8) -> (f32, f32) {
    rotate_quadrant(INV_SQRT2, INV_SQRT2, q)
}

/// Normalized 16-point `{±1, ±3} x {±1, ±3}` Square QAM coordinate (`max radius = 1.0`).
#[inline]
pub(super) fn square16_point(q: u8, sub_bits: u8) -> (f32, f32) {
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
pub(super) fn v29_tribit_to_delta_p(tribit: u8) -> u8 {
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
pub(super) fn v29_delta_p_to_tribit(dp: u8) -> u8 {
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
pub(super) fn v29_point(phase_idx: u8, q1_amp_bit: u8) -> (f32, f32) {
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
pub(super) fn cross32_point(q: u8, sub_bits: u8) -> (f32, f32) {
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
