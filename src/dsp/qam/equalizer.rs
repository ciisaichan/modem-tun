//! Adaptive complex equalizers (9-tap legacy NLMS + 25-tap T/2-FFE + 24-tap T-DFE Complex
//! Cholesky MMSE) and 64-phase 8-tap Hamming-sinc interpolation LUT for V.X1 HyperBand.

use super::profile::QamProfile;
use super::INV_SQRT2;

/// Half-length of the legacy 9-tap symbol-spaced complex NLMS equalizer (`-4..=+4` symbols).
pub(super) const LEGACY_EQ_HALF: usize = 4;
pub(super) const LEGACY_EQ_TAPS: usize = 2 * LEGACY_EQ_HALF + 1;

/// Wideband `V.X1 HyperBand` equalizer parameters:
/// - 160-symbol broadband Galois-LFSR QPSK training sequence (~10 ms at 16 kBd, ~13.3 ms at 12 kBd)
/// - 25-tap `T/2` fractionally-spaced FFE (`-4.0..+8.0` symbols in `0.5`-sym steps)
/// - 24-tap `T` symbol-spaced DFE (`+1..+24` symbols -> `+72` samples / `1.5 ms` at 16 kBd, `+96` / `2.0 ms` at 12 kBd)
pub(super) const VX1_EQ_TRAIN_LEN: usize = 160;
pub(super) const VX1_FFE_PRE: usize = 8; // -4.0 symbols
pub(super) const VX1_FFE_POST: usize = 16; // +8.0 symbols
pub(super) const VX1_FFE_TAPS: usize = VX1_FFE_PRE + 1 + VX1_FFE_POST; // 25 taps
pub(super) const VX1_DFE_TAPS: usize = 24;

/// 32-symbol broadband pseudo-random QPSK equalizer training sequence (V.29 Segment 3 style)
/// used by legacy voiceband ITU-T standards (`V.22`, `V.22bis`, `V.29`, `V.32`, `VX1-VB`).
pub(super) const EQ_TRAIN_SYMS: [(f32, f32); 32] = [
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
pub(super) fn build_eq_train_syms(profile: &QamProfile) -> Vec<(f32, f32)> {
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
pub(super) fn build_sinc8_lut() -> [[f32; 8]; 65] {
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
pub(super) struct QamEqualizer {
    pub(super) ffe_taps: usize,
    pub(super) ffe_pre: usize,
    pub(super) ffe_step_syms: f64,
    pub(super) dfe_taps: usize,
    pub(super) ffe_re: Vec<f32>,
    pub(super) ffe_im: Vec<f32>,
    pub(super) dfe_re: Vec<f32>,
    pub(super) dfe_im: Vec<f32>,
    /// Most recent decided ideal symbols `[c[n-1], c[n-2], ..., c[n-dfe_taps]]`.
    pub(super) dfe_hist: Vec<(f32, f32)>,
}

impl QamEqualizer {
    pub(super) fn identity(wideband_vx1: bool) -> Self {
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
    pub(super) fn post_span_syms(&self) -> usize {
        let post_taps = self.ffe_taps.saturating_sub(self.ffe_pre + 1);
        ((post_taps as f64) * self.ffe_step_syms).ceil() as usize
    }

    #[inline]
    pub(super) fn pre_span_syms(&self) -> usize {
        ((self.ffe_pre as f64) * self.ffe_step_syms).ceil() as usize
    }

    #[inline]
    pub(super) fn push_dfe_decision(&mut self, c: (f32, f32)) {
        if self.dfe_taps > 0 {
            self.dfe_hist.rotate_right(1);
            self.dfe_hist[0] = c;
        }
    }
}

/// Solve Hermitian positive-definite linear system `R * c = p` (`n x n` complex `f64`) via exact
/// Complex Cholesky factorization `R = L * L^H`, returning `w = conj(c)` so `w^T u = c^H u`.
pub(super) fn solve_hermitian_cholesky(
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
