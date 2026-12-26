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
        if x == 0.0 && self.z1 == 0.0 && self.z2 == 0.0 {
            return 0.0;
        }
        let y = self.b0 * x + self.z1;
        let mut z1 = self.b1 * x - self.a1 * y + self.z2;
        let mut z2 = self.b2 * x - self.a2 * y;
        // Flush -400 dBFS IIR tails to zero so x86_64 CPUs never hit ~150-cycle subnormal stalls.
        if z1.abs() < 1e-20 {
            z1 = 0.0;
        }
        if z2.abs() < 1e-20 {
            z2 = 0.0;
        }
        self.z1 = z1;
        self.z2 = z2;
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

/// SIMD-accelerated complex-input × real-tap FIR dot product returning `(sum(re*taps), sum(im*taps))`.
///
/// Uses 4×4-wide NEON FMA (`vfmaq_f32`) on `aarch64`, runtime-dispatched 2×8-wide AVX2+FMA
/// (`_mm256_fmadd_ps`) or 2×4-wide SSE on `x86_64`, and a portable fallback elsewhere.
#[inline]
pub fn dot_complex_real_fir(re: &[f32], im: &[f32], taps: &[f32]) -> (f32, f32) {
    let n = re.len().min(im.len()).min(taps.len());
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: `aarch64` guarantees NEON (`vfmaq_f32`); all loads stay strictly within `0..n`.
        unsafe { dot_complex_real_fir_neon(re.as_ptr(), im.as_ptr(), taps.as_ptr(), n) }
    }
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            // SAFETY: AVX2+FMA checked above; all loads stay strictly within `0..n`.
            unsafe { dot_complex_real_fir_avx2(re.as_ptr(), im.as_ptr(), taps.as_ptr(), n) }
        } else {
            // SAFETY: SSE is mandatory on x86_64; all loads stay strictly within `0..n`.
            unsafe { dot_complex_real_fir_sse(re.as_ptr(), im.as_ptr(), taps.as_ptr(), n) }
        }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        dot_complex_real_fir_scalar(&re[..n], &im[..n], &taps[..n])
    }
}

#[cfg(any(test, not(any(target_arch = "aarch64", target_arch = "x86_64"))))]
fn dot_complex_real_fir_scalar(re: &[f32], im: &[f32], taps: &[f32]) -> (f32, f32) {
    let mut z_re = 0.0f32;
    let mut z_im = 0.0f32;
    for ((&r, &i), &t) in re.iter().zip(im.iter()).zip(taps.iter()) {
        z_re += r * t;
        z_im += i * t;
    }
    (z_re, z_im)
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn dot_complex_real_fir_neon(
    re: *const f32,
    im: *const f32,
    taps: *const f32,
    n: usize,
) -> (f32, f32) {
    use std::arch::aarch64::*;
    let mut r0 = vdupq_n_f32(0.0);
    let mut r1 = vdupq_n_f32(0.0);
    let mut i0 = vdupq_n_f32(0.0);
    let mut i1 = vdupq_n_f32(0.0);
    let mut k = 0usize;
    while k + 8 <= n {
        let t0 = vld1q_f32(taps.add(k));
        let t1 = vld1q_f32(taps.add(k + 4));
        r0 = vfmaq_f32(r0, vld1q_f32(re.add(k)), t0);
        i0 = vfmaq_f32(i0, vld1q_f32(im.add(k)), t0);
        r1 = vfmaq_f32(r1, vld1q_f32(re.add(k + 4)), t1);
        i1 = vfmaq_f32(i1, vld1q_f32(im.add(k + 4)), t1);
        k += 8;
    }
    if k + 4 <= n {
        let t0 = vld1q_f32(taps.add(k));
        r0 = vfmaq_f32(r0, vld1q_f32(re.add(k)), t0);
        i0 = vfmaq_f32(i0, vld1q_f32(im.add(k)), t0);
        k += 4;
    }
    let mut z_re = vaddvq_f32(vaddq_f32(r0, r1));
    let mut z_im = vaddvq_f32(vaddq_f32(i0, i1));
    while k < n {
        let t = *taps.add(k);
        z_re += *re.add(k) * t;
        z_im += *im.add(k) * t;
        k += 1;
    }
    (z_re, z_im)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_complex_real_fir_avx2(
    re: *const f32,
    im: *const f32,
    taps: *const f32,
    n: usize,
) -> (f32, f32) {
    use std::arch::x86_64::*;
    let mut r0 = _mm256_setzero_ps();
    let mut r1 = _mm256_setzero_ps();
    let mut i0 = _mm256_setzero_ps();
    let mut i1 = _mm256_setzero_ps();
    let mut k = 0usize;
    while k + 16 <= n {
        let t0 = _mm256_loadu_ps(taps.add(k));
        let t1 = _mm256_loadu_ps(taps.add(k + 8));
        r0 = _mm256_fmadd_ps(_mm256_loadu_ps(re.add(k)), t0, r0);
        i0 = _mm256_fmadd_ps(_mm256_loadu_ps(im.add(k)), t0, i0);
        r1 = _mm256_fmadd_ps(_mm256_loadu_ps(re.add(k + 8)), t1, r1);
        i1 = _mm256_fmadd_ps(_mm256_loadu_ps(im.add(k + 8)), t1, i1);
        k += 16;
    }
    if k + 8 <= n {
        let t0 = _mm256_loadu_ps(taps.add(k));
        r0 = _mm256_fmadd_ps(_mm256_loadu_ps(re.add(k)), t0, r0);
        i0 = _mm256_fmadd_ps(_mm256_loadu_ps(im.add(k)), t0, i0);
        k += 8;
    }
    let r_sum = _mm256_add_ps(r0, r1);
    let i_sum = _mm256_add_ps(i0, i1);
    let mut r_arr = [0.0f32; 8];
    let mut i_arr = [0.0f32; 8];
    _mm256_storeu_ps(r_arr.as_mut_ptr(), r_sum);
    _mm256_storeu_ps(i_arr.as_mut_ptr(), i_sum);
    let mut z_re =
        ((r_arr[0] + r_arr[1]) + (r_arr[2] + r_arr[3])) + ((r_arr[4] + r_arr[5]) + (r_arr[6] + r_arr[7]));
    let mut z_im =
        ((i_arr[0] + i_arr[1]) + (i_arr[2] + i_arr[3])) + ((i_arr[4] + i_arr[5]) + (i_arr[6] + i_arr[7]));
    while k < n {
        let t = *taps.add(k);
        z_re += *re.add(k) * t;
        z_im += *im.add(k) * t;
        k += 1;
    }
    (z_re, z_im)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse")]
unsafe fn dot_complex_real_fir_sse(
    re: *const f32,
    im: *const f32,
    taps: *const f32,
    n: usize,
) -> (f32, f32) {
    use std::arch::x86_64::*;
    let mut r0 = _mm_setzero_ps();
    let mut r1 = _mm_setzero_ps();
    let mut i0 = _mm_setzero_ps();
    let mut i1 = _mm_setzero_ps();
    let mut k = 0usize;
    while k + 8 <= n {
        let t0 = _mm_loadu_ps(taps.add(k));
        let t1 = _mm_loadu_ps(taps.add(k + 4));
        r0 = _mm_add_ps(r0, _mm_mul_ps(_mm_loadu_ps(re.add(k)), t0));
        i0 = _mm_add_ps(i0, _mm_mul_ps(_mm_loadu_ps(im.add(k)), t0));
        r1 = _mm_add_ps(r1, _mm_mul_ps(_mm_loadu_ps(re.add(k + 4)), t1));
        i1 = _mm_add_ps(i1, _mm_mul_ps(_mm_loadu_ps(im.add(k + 4)), t1));
        k += 8;
    }
    if k + 4 <= n {
        let t0 = _mm_loadu_ps(taps.add(k));
        r0 = _mm_add_ps(r0, _mm_mul_ps(_mm_loadu_ps(re.add(k)), t0));
        i0 = _mm_add_ps(i0, _mm_mul_ps(_mm_loadu_ps(im.add(k)), t0));
        k += 4;
    }
    let mut r_arr = [0.0f32; 4];
    let mut i_arr = [0.0f32; 4];
    _mm_storeu_ps(r_arr.as_mut_ptr(), _mm_add_ps(r0, r1));
    _mm_storeu_ps(i_arr.as_mut_ptr(), _mm_add_ps(i0, i1));
    let mut z_re = (r_arr[0] + r_arr[1]) + (r_arr[2] + r_arr[3]);
    let mut z_im = (i_arr[0] + i_arr[1]) + (i_arr[2] + i_arr[3]);
    while k < n {
        let t = *taps.add(k);
        z_re += *re.add(k) * t;
        z_im += *im.add(k) * t;
        k += 1;
    }
    (z_re, z_im)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simd_complex_real_fir_matches_scalar_across_lengths() {
        for &len in &[0usize, 1, 3, 4, 7, 8, 15, 16, 17, 65, 73, 161, 181, 321, 481] {
            let re: Vec<f32> = (0..len).map(|k| (k as f32 * 0.37).sin()).collect();
            let im: Vec<f32> = (0..len).map(|k| (k as f32 * 0.53).cos()).collect();
            let taps: Vec<f32> = (0..len).map(|k| (k as f32 * 0.19).sin() * 0.1).collect();
            let (sr, si) = dot_complex_real_fir_scalar(&re, &im, &taps);
            let (vr, vi) = dot_complex_real_fir(&re, &im, &taps);
            assert!(
                (sr - vr).abs() < 1e-4 && (si - vi).abs() < 1e-4,
                "len={} scalar=({},{}) simd=({},{})",
                len,
                sr,
                si,
                vr,
                vi
            );
        }
    }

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
