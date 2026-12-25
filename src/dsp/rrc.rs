//! Digital filter designers and stateful line filters:
//! - Root-Raised-Cosine (RRC) pulse-shaping & matched filters for V.22 / V.22bis / V.29 / V.32
//! - Blackman-windowed linear-phase sinc FIR low-pass filter for narrowband FSK FDD isolation
//! - 4th-order Butterworth 300–3400 Hz PSTN telephone voiceband simulator filter

use std::f64::consts::{PI, TAU};

/// Design a unit-energy Root-Raised-Cosine (RRC) FIR filter.
///
/// Convolving `h` with itself produces a Raised-Cosine impulse response with peak `1.0`
/// and near-zero Inter-Symbol Interference (ISI) at integer multiples of `sps`.
pub fn design_rrc(sps: usize, alpha: f64, half_span_syms: usize) -> Vec<f32> {
    let half_taps = half_span_syms * sps;
    let total_taps = 2 * half_taps + 1;
    let mut taps = vec![0.0f64; total_taps];

    for (idx, tap) in taps.iter_mut().enumerate() {
        let t = (idx as isize - half_taps as isize) as f64 / sps as f64;
        *tap = if t.abs() < 1e-10 {
            1.0 - alpha + (4.0 * alpha / PI)
        } else if (4.0 * alpha * t).abs().sub_abs(1.0) < 1e-7 {
            let a = PI / (4.0 * alpha);
            (alpha / 2.0f64.sqrt())
                * ((1.0 + 2.0 / PI) * a.sin() + (1.0 - 2.0 / PI) * a.cos())
        } else {
            let num = (PI * t * (1.0 - alpha)).sin()
                + 4.0 * alpha * t * (PI * t * (1.0 + alpha)).cos();
            let den = PI * t * (1.0 - (4.0 * alpha * t).powi(2));
            num / den
        };
    }

    // Normalize to unit L2 energy so `dot(h, h) == 1.0`.
    let energy: f64 = taps.iter().map(|v| v * v).sum();
    let inv_norm = 1.0 / energy.sqrt().max(1e-12);
    taps.into_iter().map(|v| (v * inv_norm) as f32).collect()
}

trait SubAbs {
    fn sub_abs(self, other: f64) -> f64;
}
impl SubAbs for f64 {
    fn sub_abs(self, other: f64) -> f64 {
        (self - other).abs()
    }
}

/// Design a Blackman-windowed linear-phase low-pass FIR filter normalized to unity DC gain.
pub fn design_lowpass_fir(cutoff_hz: f64, sample_rate: f64, num_taps: usize) -> Vec<f32> {
    let n = if num_taps.is_multiple_of(2) {
        num_taps + 1
    } else {
        num_taps
    };
    let mid = (n - 1) as f64 * 0.5;
    let fc = cutoff_hz / sample_rate;
    let mut taps = vec![0.0f64; n];

    for (i, tap) in taps.iter_mut().enumerate() {
        let m = i as f64 - mid;
        let sinc = if m.abs() < 1e-10 {
            2.0 * fc
        } else {
            (TAU * fc * m).sin() / (PI * m)
        };
        let w = 0.42
            - 0.5 * (TAU * i as f64 / (n - 1) as f64).cos()
            + 0.08 * (2.0 * TAU * i as f64 / (n - 1) as f64).cos();
        *tap = sinc * w;
    }

    let sum: f64 = taps.iter().sum();
    let inv = 1.0 / sum.max(1e-12);
    taps.into_iter().map(|v| (v * inv) as f32).collect()
}

/// Direct Form II Transposed 2nd-order biquad section.
#[derive(Clone, Debug)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn highpass(freq_hz: f64, q: f64, sr: f64) -> Self {
        let w0 = TAU * freq_hz / sr;
        let cos_w = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: (((1.0 + cos_w) * 0.5) / a0) as f32,
            b1: (-(1.0 + cos_w) / a0) as f32,
            b2: (((1.0 + cos_w) * 0.5) / a0) as f32,
            a1: ((-2.0 * cos_w) / a0) as f32,
            a2: ((1.0 - alpha) / a0) as f32,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn lowpass(freq_hz: f64, q: f64, sr: f64) -> Self {
        let w0 = TAU * freq_hz / sr;
        let cos_w = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: (((1.0 - cos_w) * 0.5) / a0) as f32,
            b1: ((1.0 - cos_w) / a0) as f32,
            b2: (((1.0 - cos_w) * 0.5) / a0) as f32,
            a1: ((-2.0 * cos_w) / a0) as f32,
            a2: ((1.0 - alpha) / a0) as f32,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Simulated PSTN analog telephone voiceband filter (ITU-T G.712-inspired:
/// 2nd-order transformer-coupled 220 Hz HPF + 4th-order 3450 Hz PCM codec LPF).
#[derive(Clone, Debug)]
pub struct PstnLineFilter {
    hp1: Biquad,
    lp1: Biquad,
    lp2: Biquad,
}

impl PstnLineFilter {
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate as f64;
        Self {
            hp1: Biquad::highpass(220.0, std::f64::consts::FRAC_1_SQRT_2, sr),
            lp1: Biquad::lowpass(3450.0, 0.5412, sr),
            lp2: Biquad::lowpass(3450.0, 1.3066, sr),
        }
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let y = self.hp1.process(x);
        let y = self.lp1.process(y);
        self.lp2.process(y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rrc_matched_filter_has_zero_isi() {
        for (sps, alpha, span) in [(80, 0.75, 4), (20, 0.25, 6)] {
            let h = design_rrc(sps, alpha, span);
            let len = h.len();
            let conv_len = 2 * len - 1;
            let mut rc = vec![0.0f64; conv_len];
            for i in 0..len {
                for j in 0..len {
                    rc[i + j] += h[i] as f64 * h[j] as f64;
                }
            }
            let center = len - 1;
            assert!(
                (rc[center] - 1.0).abs() < 1e-4,
                "RC peak should be 1.0, got {}",
                rc[center]
            );
            for k in 1..=3 {
                let isi = rc[center + k * sps].abs();
                assert!(
                    isi < 0.015,
                    "RRC (sps={}, alpha={}) ISI at +{} sym too high: {}",
                    sps,
                    alpha,
                    k,
                    isi
                );
            }
        }
    }
}
