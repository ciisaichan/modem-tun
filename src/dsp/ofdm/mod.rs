//! `V.X2 HyperOFDM v2.0` — 512-point real baseband DMT-OFDM physical layer pushing PC
//! 44.1 / 48 kHz audio interfaces toward Shannon capacity (`~169 kbps` net / `~193 kbps` raw mono,
//! `~338 kbps` net / `~387 kbps` raw full-duplex stereo).

mod demodulator;
mod modulator;
mod sounder;
mod sra;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::Fft;

use crate::config::{Vx2Profile, VX2_PILOT_BINS, VX2_SUBBANDS};
use crate::telemetry::ConstellationPoint;

pub use self::demodulator::OfdmDemodulator;
pub use self::modulator::OfdmModulator;
pub use self::sounder::{analyze_vx2_sounder, gen_vx2_sounder, Vx2LineProbeResult};
pub use self::sra::SraController;

pub const OFDM_FFT_LEN: usize = 512;
pub const STS_PERIOD: usize = 128;
pub const STS_CP: usize = 32;
pub const STS_TOTAL_LEN: usize = STS_CP + STS_PERIOD * 4; // 544 samples (11.33 ms)
pub const LTS_CP: usize = 64;
pub const LTS_TOTAL_LEN: usize = LTS_CP + OFDM_FFT_LEN * 2; // 1088 samples (22.67 ms)

/// Fixed cyclic prefix length used for the self-describing QPSK `SIG` symbol(s) so RX can
/// always decode `SIG` before knowing the dynamic per-frame `data_cp_len` (SRA).
pub(super) const SIG_CP: usize = 64;
pub(super) const SIG_MAGIC_SRA: u8 = 0xD3;
/// Self-describing SIG header: `[magic(1), flags(1), len(2), profile(4), crc16(2)] = 10 bytes (80 bits)`.
pub(super) const SIG_BYTES: usize = 10;
pub(super) const SIG_BITS: usize = SIG_BYTES * 8;

/// Precomputed active bin layout for a given [`Vx2Profile`].
#[derive(Clone, Debug)]
pub(super) struct ActiveLayout {
    /// `(fft_bin, bits_per_sc)` for every active data subcarrier in ascending frequency order.
    pub(super) data_bins: Vec<(usize, u8)>,
    /// Active pilot FFT bin indices (only pilots inside active subbands).
    pub(super) pilot_bins: Vec<usize>,
    /// Union of all active bins (data + pilot), sorted.
    pub(super) all_bins: Vec<usize>,
    /// Total raw data bits per OFDM data symbol.
    pub(super) bits_per_sym: usize,
    /// Number of SIG OFDM symbols (`1` on wideband, `2` on narrowband PSTN).
    pub(super) sig_syms: usize,
    /// Center bin index used as origin for linear SCO phase regression.
    pub(super) mid_bin: f32,
    /// Highest active bits/subcarrier (used to filter plotted constellation points cleanly).
    pub(super) dominant_bits: u8,
}

impl ActiveLayout {
    pub(super) fn from_profile(profile: &Vx2Profile) -> Self {
        let mut data_bins = Vec::with_capacity(216);
        let mut pilot_bins = Vec::with_capacity(12);
        let mut all_bins = Vec::with_capacity(228);
        let mut bits_per_sym = 0usize;

        for (sb_idx, &(lo, hi)) in VX2_SUBBANDS.iter().enumerate() {
            let b = profile.subband_bits[sb_idx];
            if b == 0 {
                continue;
            }
            for bin in lo..=hi {
                all_bins.push(bin);
                if VX2_PILOT_BINS.contains(&bin) {
                    pilot_bins.push(bin);
                } else {
                    data_bins.push((bin, b));
                    bits_per_sym += b as usize;
                }
            }
        }

        let mid_bin = if all_bins.is_empty() {
            100.0
        } else {
            (all_bins[0] + *all_bins.last().unwrap()) as f32 * 0.5
        };
        let sig_syms = if data_bins.len() < 48 { 3 } else { 1 };
        let dominant_bits = profile.dominant_bits_per_sc();

        Self {
            data_bins,
            pilot_bins,
            all_bins,
            bits_per_sym,
            sig_syms,
            mid_bin,
            dominant_bits,
        }
    }
}

/// Deterministic Newman/Schroeder low-PAPR unit complex phasor for bin `k` of the LTS.
#[inline]
pub fn lts_symbol_at_bin(k: usize) -> Complex<f32> {
    // Quadratic Schroeder phase across bins produces a very flat time-domain envelope (~5 dB PAPR).
    let kf = k as f32;
    let phase = std::f32::consts::PI * (kf * kf) / 229.0 + 0.37 * kf;
    Complex::new(phase.cos(), phase.sin())
}

/// Deterministic BPSK/QPSK per-symbol scrambling mask (`1, j, -1, -j`) preventing periodic PAPR spikes.
#[inline]
pub(super) fn symbol_phase_mask(sym_idx: usize, bin: usize) -> u8 {
    let mut x = (sym_idx as u32)
        .wrapping_mul(0x9E37_79B9)
        .xor_with((bin as u32).wrapping_mul(0x85EB_CA6B));
    x ^= x >> 13;
    x = x.wrapping_mul(0xC2B2_AE35);
    ((x >> 16) & 0b11) as u8
}

trait U32Xor {
    fn xor_with(self, rhs: u32) -> u32;
}
impl U32Xor for u32 {
    #[inline]
    fn xor_with(self, rhs: u32) -> u32 {
        self ^ rhs
    }
}

#[inline]
pub(super) fn apply_quad_rot(c: Complex<f32>, q: u8) -> Complex<f32> {
    match q & 3 {
        0 => c,
        1 => Complex::new(-c.im, c.re),
        2 => Complex::new(-c.re, -c.im),
        _ => Complex::new(c.im, -c.re),
    }
}

#[inline]
pub(super) fn undo_quad_rot(c: Complex<f32>, q: u8) -> Complex<f32> {
    match q & 3 {
        0 => c,
        1 => Complex::new(c.im, -c.re),
        2 => Complex::new(-c.re, -c.im),
        _ => Complex::new(-c.im, c.re),
    }
}

/// Deterministic BPSK pilot polarity `±1.0` for `(sym_idx, bin)`.
#[inline]
pub(super) fn pilot_polarity(sym_idx: usize, bin: usize) -> f32 {
    if (symbol_phase_mask(sym_idx.wrapping_add(17), bin) & 1) == 0 {
        1.0
    } else {
        -1.0
    }
}

#[inline]
pub(super) fn gray_to_bin(mut g: usize) -> usize {
    g ^= g >> 16;
    g ^= g >> 8;
    g ^= g >> 4;
    g ^= g >> 2;
    g ^= g >> 1;
    g
}

#[inline]
pub(super) const fn bin_to_gray(b: usize) -> usize {
    b ^ (b >> 1)
}

/// Unit-energy 1D PAM scale `sqrt(3 / (2 * (M_axis^2 - 1)))` for `b` bits/subcarrier (`b in {2,4,6,8,10}`).
#[inline]
pub(super) fn qam_axis_norm(bits_per_sc: u8) -> (usize, f32) {
    let m = (bits_per_sc / 2).clamp(1, 5) as usize;
    let m_axis = 1usize << m;
    let norm = (3.0f32 / (2.0 * (m_axis * m_axis - 1) as f32)).sqrt();
    (m_axis, norm)
}

/// Map `bits_per_sc` MSB-first bits (`2, 4, 6, 8, or 10`) into a unit-energy Gray-coded square QAM point.
#[inline]
pub(super) fn map_gray_qam(bits: &[u8], bits_per_sc: u8) -> Complex<f32> {
    let m = (bits_per_sc / 2) as usize;
    let (m_axis, norm) = qam_axis_norm(bits_per_sc);
    let mut gi = 0usize;
    let mut gq = 0usize;
    for j in 0..m {
        gi = (gi << 1) | (bits.get(j).copied().unwrap_or(0) as usize & 1);
        gq = (gq << 1) | (bits.get(m + j).copied().unwrap_or(0) as usize & 1);
    }
    let li = (2 * gray_to_bin(gi) as i32 - (m_axis as i32 - 1)) as f32 * norm;
    let lq = (2 * gray_to_bin(gq) as i32 - (m_axis as i32 - 1)) as f32 * norm;
    Complex::new(li, lq)
}

/// Compile-time nearest opposite-bit neighbor table `(left_opp, right_opp)` for 1D Gray PAM
/// (`m in 1..=5`, `m_axis = 2^m <= 32`). `0xFF` means no opposite-bit point on that side.
const fn build_gray_pam_opp_lut(m: usize) -> ([[u8; 5]; 32], [[u8; 5]; 32]) {
    let m_axis = 1usize << m;
    let mut left = [[0xFFu8; 5]; 32];
    let mut right = [[0xFFu8; 5]; 32];
    let mut idx = 0usize;
    while idx < m_axis {
        let g = bin_to_gray(idx);
        let mut bit_pos = 0usize;
        while bit_pos < m {
            let shift = m - 1 - bit_pos;
            let bit = (g >> shift) & 1;
            let mut j = idx;
            while j > 0 {
                j -= 1;
                if ((bin_to_gray(j) >> shift) & 1) != bit {
                    left[idx][bit_pos] = j as u8;
                    break;
                }
            }
            let mut k = idx + 1;
            while k < m_axis {
                if ((bin_to_gray(k) >> shift) & 1) != bit {
                    right[idx][bit_pos] = k as u8;
                    break;
                }
                k += 1;
            }
            bit_pos += 1;
        }
        idx += 1;
    }
    (left, right)
}

const GRAY_PAM_OPP_M1: ([[u8; 5]; 32], [[u8; 5]; 32]) = build_gray_pam_opp_lut(1);
const GRAY_PAM_OPP_M2: ([[u8; 5]; 32], [[u8; 5]; 32]) = build_gray_pam_opp_lut(2);
const GRAY_PAM_OPP_M3: ([[u8; 5]; 32], [[u8; 5]; 32]) = build_gray_pam_opp_lut(3);
const GRAY_PAM_OPP_M4: ([[u8; 5]; 32], [[u8; 5]; 32]) = build_gray_pam_opp_lut(4);
const GRAY_PAM_OPP_M5: ([[u8; 5]; 32], [[u8; 5]; 32]) = build_gray_pam_opp_lut(5);

/// Compute exact max-log LLRs (`> 0 => bit 0`, `< 0 => bit 1`) for one 1D Gray-coded PAM axis
/// in `O(m)` time using nearest-opposite-neighbor LUTs (exact bit-for-bit match to exhaustive
/// `O(2^m * m)` search because `(y - coord(j))^2` is strictly unimodal in `j`).
#[inline]
pub(super) fn demap_gray_pam_axis(
    y: f32,
    m: usize,
    m_axis: usize,
    norm: f32,
    var_1d: f32,
    out_llrs: &mut Vec<f32>,
) -> (f32, usize) {
    let span = (m_axis - 1) as f32;
    let inv_norm = 1.0 / norm;
    let best_idx = (((y * inv_norm + span) * 0.5).round().clamp(0.0, span)) as usize;
    let best_coord = (2 * best_idx as i32 - (m_axis as i32 - 1)) as f32 * norm;
    let best_diff = y - best_coord;
    let best_d2 = best_diff * best_diff;

    let (left_lut, right_lut) = match m {
        1 => (&GRAY_PAM_OPP_M1.0, &GRAY_PAM_OPP_M1.1),
        2 => (&GRAY_PAM_OPP_M2.0, &GRAY_PAM_OPP_M2.1),
        3 => (&GRAY_PAM_OPP_M3.0, &GRAY_PAM_OPP_M3.1),
        4 => (&GRAY_PAM_OPP_M4.0, &GRAY_PAM_OPP_M4.1),
        _ => (&GRAY_PAM_OPP_M5.0, &GRAY_PAM_OPP_M5.1),
    };

    let best_gray = bin_to_gray(best_idx);
    let left_row = &left_lut[best_idx];
    let right_row = &right_lut[best_idx];
    let inv_2var = 1.0 / (2.0 * var_1d.max(1e-5));
    let m_minus_1 = m_axis as i32 - 1;

    for bit_pos in 0..m {
        let mut opp_d2 = f32::MAX;
        let l_idx = left_row[bit_pos];
        if l_idx != 0xFF {
            let c = (2 * l_idx as i32 - m_minus_1) as f32 * norm;
            let d = y - c;
            opp_d2 = d * d;
        }
        let r_idx = right_row[bit_pos];
        if r_idx != 0xFF {
            let c = (2 * r_idx as i32 - m_minus_1) as f32 * norm;
            let d = y - c;
            let d2 = d * d;
            if d2 < opp_d2 {
                opp_d2 = d2;
            }
        }
        let bit = (best_gray >> (m - 1 - bit_pos)) & 1;
        let diff_d2 = if bit == 0 {
            opp_d2 - best_d2
        } else {
            best_d2 - opp_d2
        };
        let llr = (diff_d2 * inv_2var).clamp(-40.0, 40.0);
        out_llrs.push(llr);
    }
    (best_coord, best_idx)
}

/// Demap a complex equalized symbol into `bits_per_sc` soft LLRs and a UI [`ConstellationPoint`].
#[inline]
pub(super) fn demap_gray_qam_soft(
    z: Complex<f32>,
    bits_per_sc: u8,
    eff_noise_var: f32,
    out_llrs: &mut Vec<f32>,
) -> ConstellationPoint {
    let m = (bits_per_sc / 2) as usize;
    let (m_axis, norm) = qam_axis_norm(bits_per_sc);
    let var_1d = (eff_noise_var * 0.5).clamp(2e-5, 2.0);

    let (ci, idx_i) = demap_gray_pam_axis(z.re, m, m_axis, norm, var_1d, out_llrs);
    let (cq, idx_q) = demap_gray_pam_axis(z.im, m, m_axis, norm, var_1d, out_llrs);

    let d_min = (2.0 * norm).max(1e-4);
    let evm = (z.re - ci).hypot(z.im - cq) / d_min;

    // Map full `M_axis x M_axis` grid smoothly inside `[-0.70, +0.70]^2` (corner radius <= 0.99).
    let max_coord = ((m_axis - 1) as f32 * norm).max(1e-4);
    let ui_scale = 0.70 / max_coord;
    let q_quad = u8::from(idx_i >= m_axis / 2) | (u8::from(idx_q >= m_axis / 2) << 1);

    ConstellationPoint {
        x: (z.re * ui_scale).clamp(-1.05, 1.05),
        y: (z.im * ui_scale).clamp(-1.05, 1.05),
        symbol: q_quad,
        evm,
    }
}

/// Generate ideal normalized constellation target coordinates for Dear ImGui visualization.
pub fn ideal_qam_targets(bits_per_sc: u8) -> Vec<(f32, f32, &'static str)> {
    let (m_axis, norm) = qam_axis_norm(bits_per_sc);
    let max_coord = ((m_axis - 1) as f32 * norm).max(1e-4);
    let ui_scale = 0.70 / max_coord;
    let mut out = Vec::with_capacity(m_axis * m_axis);
    for iy in 0..m_axis {
        let cy = (2 * iy as i32 - (m_axis as i32 - 1)) as f32 * norm * ui_scale;
        for ix in 0..m_axis {
            let cx = (2 * ix as i32 - (m_axis as i32 - 1)) as f32 * norm * ui_scale;
            let lbl = if m_axis == 2 {
                match (ix, iy) {
                    (1, 1) => "11",
                    (0, 1) => "01",
                    (0, 0) => "00",
                    _ => "10",
                }
            } else {
                ""
            };
            out.push((cx, cy, lbl));
        }
    }
    out
}

/// Standard CRC-16-CCITT (`poly = 0x1021, init = 0xFFFF`) protecting the OFDM SIG header.
pub(super) fn crc16_ccitt(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Synthesize one 512-sample real time-domain OFDM symbol from positive bins `X[1..255]`
/// into pre-allocated `out_time`, reusing `work` and `scratch` with zero heap allocations.
pub(super) fn ifft_real_symbol_into(
    ifft: &Arc<dyn Fft<f32>>,
    freq_pos: &[Complex<f32>],
    active_count: usize,
    work: &mut [Complex<f32>],
    scratch: &mut [Complex<f32>],
    out_time: &mut [f32; OFDM_FFT_LEN],
) {
    work[0] = Complex::new(0.0, 0.0);
    work[OFDM_FFT_LEN / 2] = Complex::new(0.0, 0.0);
    for k in 1..(OFDM_FFT_LEN / 2) {
        let v = freq_pos[k];
        work[k] = v;
        work[OFDM_FFT_LEN - k] = v.conj();
    }
    ifft.process_with_scratch(work, scratch);
    // For unit-energy positive bins `E[|X_k|^2] = 1`, `E[ifft[n].re^2] = 2 * active_count`.
    // Scale to nominal RMS = 0.25 so STS, LTS, SIG, and DATA all have identical envelope!
    let scale = 0.25 / (2.0 * active_count.max(1) as f32).sqrt();
    for i in 0..OFDM_FFT_LEN {
        out_time[i] = work[i].re * scale;
    }
}

/// Synthesize one 512-sample real time-domain OFDM symbol from positive bins `X[1..255]`,
/// normalized to target RMS `~0.24` (matching unit-energy active bins).
pub(super) fn ifft_real_symbol(ifft: &Arc<dyn Fft<f32>>, freq_pos: &[Complex<f32>], active_count: usize) -> Vec<f32> {
    let mut work = vec![Complex::new(0.0f32, 0.0f32); OFDM_FFT_LEN];
    let mut scratch = vec![Complex::new(0.0f32, 0.0f32); ifft.get_inplace_scratch_len()];
    let mut out = [0.0f32; OFDM_FFT_LEN];
    ifft_real_symbol_into(ifft, freq_pos, active_count, &mut work, &mut scratch, &mut out);
    out.to_vec()
}

/// Build the 512-sample STS waveform (`4 × 128` exact periods) populated on multiples of 4
/// inside the active bins of `layout` (or full-band `k = 8, 12, ..., 212`).
pub(super) fn build_sts_base(ifft: &Arc<dyn Fft<f32>>, active_bins: &[usize]) -> Vec<f32> {
    let mut freq = vec![Complex::new(0.0, 0.0); OFDM_FFT_LEN / 2];
    let mut count = 0usize;
    for &k in active_bins {
        if k >= 8 && k <= 228 && k % 4 == 0 {
            let idx = (k / 4) as f32;
            let phase = std::f32::consts::PI * idx * idx / 57.0;
            freq[k] = Complex::new(phase.cos(), phase.sin());
            count += 1;
        }
    }
    // Safety fallback if somehow fewer than 4 multiples of 4 were active.
    if count < 4 {
        for k in (8..=32).step_by(4) {
            let idx = (k / 4) as f32;
            let phase = std::f32::consts::PI * idx * idx / 8.0;
            freq[k] = Complex::new(phase.cos(), phase.sin());
            count += 1;
        }
    }
    ifft_real_symbol(ifft, &freq, count)
}

/// Build the 512-sample LTS waveform populated on all `active_bins` using [`lts_symbol_at_bin`].
pub(super) fn build_lts_base(ifft: &Arc<dyn Fft<f32>>, active_bins: &[usize]) -> Vec<f32> {
    let mut freq = vec![Complex::new(0.0, 0.0); OFDM_FFT_LEN / 2];
    for &k in active_bins {
        if k > 0 && k < OFDM_FFT_LEN / 2 {
            freq[k] = lts_symbol_at_bin(k);
        }
    }
    ifft_real_symbol(ifft, &freq, active_bins.len())
}

/// Append `sym` preceded by its last `cp_len` samples as Cyclic Prefix.
pub(super) fn push_with_cp(out: &mut Vec<f32>, sym: &[f32], cp_len: usize) {
    let n = sym.len();
    out.extend_from_slice(&sym[n - cp_len..n]);
    out.extend_from_slice(sym);
}

/// Return true when a `Vx2Profile` operates on a wideband channel (at least one subband above SB0).
#[inline]
pub(super) fn is_wideband_profile(profile: &Vx2Profile) -> bool {
    profile.subband_bits[1..].iter().any(|&b| b > 0)
}

/// Map FFT bin `k` (`4..=231`) to its `VX2_SUBBANDS` index (`0..=7`).
#[inline]
pub(super) fn subband_index_of_bin(k: usize) -> Option<usize> {
    for (sb_idx, &(lo, hi)) in VX2_SUBBANDS.iter().enumerate() {
        if k >= lo && k <= hi {
            return Some(sb_idx);
        }
    }
    None
}
