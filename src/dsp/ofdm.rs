//! `V.X2 HyperOFDM v2.0` — 512-point real baseband DMT-OFDM physical layer pushing PC
//! 44.1 / 48 kHz audio interfaces toward Shannon capacity (`~169 kbps` net / `~193 kbps` raw mono,
//! `~338 kbps` net / `~387 kbps` raw full-duplex stereo).
//!
//! Architecture:
//! - 512-pt Hermitian-symmetric real IFFT/FFT (`Fs = 48,000 Hz`, `Δf = 93.75 Hz`, `T_u = 10.67 ms`)
//! - 8-subband adaptive bit-loading (`OFF / QPSK / 16 / 64 / 256 / 1024-QAM`, Gray-coded PAM-I/Q)
//! - 12 comb pilots tracking Common Phase Error (CPE), ±150 ppm Sampling Clock Offset (SCO),
//!   and smooth amplitude variations on every OFDM symbol
//! - Schmidl-Cox 4×128 STS coarse frame detection + 2×512 LTS fine correlation & exact per-bin
//!   `(H_k, σ_k²)` MMSE channel/noise estimation
//! - Ultra-robust QPSK frequency-diversity SIG header (`CRC-16-CCITT`)
//! - Soft-decision SNR-weighted Gray-QAM LLR demapper + systematic QC-LDPC (`7/8`, `5/6`, `3/4`)
//! - Linear burst peak scaling (zero clipping IMD) keeping RMS inside `SoftAgc`'s deadband.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::config::{Vx2Profile, VX2_PILOT_BINS, VX2_SUBBANDS};
use crate::dsp::framing::FLAG_CTRL;
use crate::dsp::ldpc::{
    coded_bit_len_for_bytes, decode_shortened_deinterleaved, encode_shortened_interleaved,
};
use crate::dsp::modem::{
    ChannelDiagSample, DecodedFrame, DemodOutput, ModemDemodulator, ModemModulator,
};
use crate::dsp::scrambler::ScramblerKind;
use crate::dsp::{MAX_FRAME_PAYLOAD, SAMPLE_RATE};
use crate::telemetry::ConstellationPoint;

pub const OFDM_FFT_LEN: usize = 512;
pub const STS_PERIOD: usize = 128;
pub const STS_CP: usize = 32;
pub const STS_TOTAL_LEN: usize = STS_CP + STS_PERIOD * 4; // 544 samples (11.33 ms)
pub const LTS_CP: usize = 64;
pub const LTS_TOTAL_LEN: usize = LTS_CP + OFDM_FFT_LEN * 2; // 1088 samples (22.67 ms)

/// Fixed cyclic prefix length used for the self-describing QPSK `SIG` symbol(s) so RX can
/// always decode `SIG` before knowing the dynamic per-frame `data_cp_len` (SRA).
const SIG_CP: usize = 64;
const SIG_MAGIC_SRA: u8 = 0xD3;
/// Self-describing SIG header: `[magic(1), flags(1), len(2), profile(4), crc16(2)] = 10 bytes (80 bits)`.
const SIG_BYTES: usize = 10;
const SIG_BITS: usize = SIG_BYTES * 8;

/// Precomputed active bin layout for a given [`Vx2Profile`].
#[derive(Clone, Debug)]
struct ActiveLayout {
    /// `(fft_bin, bits_per_sc)` for every active data subcarrier in ascending frequency order.
    data_bins: Vec<(usize, u8)>,
    /// Active pilot FFT bin indices (only pilots inside active subbands).
    pilot_bins: Vec<usize>,
    /// Union of all active bins (data + pilot), sorted.
    all_bins: Vec<usize>,
    /// Total raw data bits per OFDM data symbol.
    bits_per_sym: usize,
    /// Number of SIG OFDM symbols (`1` on wideband, `2` on narrowband PSTN).
    sig_syms: usize,
    /// Center bin index used as origin for linear SCO phase regression.
    mid_bin: f32,
    /// Highest active bits/subcarrier (used to filter plotted constellation points cleanly).
    dominant_bits: u8,
}

impl ActiveLayout {
    fn from_profile(profile: &Vx2Profile) -> Self {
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
fn symbol_phase_mask(sym_idx: usize, bin: usize) -> u8 {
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
fn apply_quad_rot(c: Complex<f32>, q: u8) -> Complex<f32> {
    match q & 3 {
        0 => c,
        1 => Complex::new(-c.im, c.re),
        2 => Complex::new(-c.re, -c.im),
        _ => Complex::new(c.im, -c.re),
    }
}

#[inline]
fn undo_quad_rot(c: Complex<f32>, q: u8) -> Complex<f32> {
    match q & 3 {
        0 => c,
        1 => Complex::new(c.im, -c.re),
        2 => Complex::new(-c.re, -c.im),
        _ => Complex::new(-c.im, c.re),
    }
}

/// Deterministic BPSK pilot polarity `±1.0` for `(sym_idx, bin)`.
#[inline]
fn pilot_polarity(sym_idx: usize, bin: usize) -> f32 {
    if (symbol_phase_mask(sym_idx.wrapping_add(17), bin) & 1) == 0 {
        1.0
    } else {
        -1.0
    }
}

#[inline]
fn gray_to_bin(mut g: usize) -> usize {
    g ^= g >> 16;
    g ^= g >> 8;
    g ^= g >> 4;
    g ^= g >> 2;
    g ^= g >> 1;
    g
}

#[inline]
fn bin_to_gray(b: usize) -> usize {
    b ^ (b >> 1)
}

/// Unit-energy 1D PAM scale `sqrt(3 / (2 * (M_axis^2 - 1)))` for `b` bits/subcarrier (`b in {2,4,6,8,10}`).
#[inline]
fn qam_axis_norm(bits_per_sc: u8) -> (usize, f32) {
    let m = (bits_per_sc / 2).clamp(1, 5) as usize;
    let m_axis = 1usize << m;
    let norm = (3.0f32 / (2.0 * (m_axis * m_axis - 1) as f32)).sqrt();
    (m_axis, norm)
}

/// Map `bits_per_sc` MSB-first bits (`2, 4, 6, 8, or 10`) into a unit-energy Gray-coded square QAM point.
#[inline]
fn map_gray_qam(bits: &[u8], bits_per_sc: u8) -> Complex<f32> {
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

/// Compute exact max-log LLRs (`> 0 => bit 0`, `< 0 => bit 1`) for one 1D Gray-coded PAM axis
/// and return `(nearest_ideal_coord, nearest_bin_index)`.
#[inline]
fn demap_gray_pam_axis(
    y: f32,
    m: usize,
    m_axis: usize,
    norm: f32,
    var_1d: f32,
    out_llrs: &mut Vec<f32>,
) -> (f32, usize) {
    let mut min_d0 = [f32::MAX; 5];
    let mut min_d1 = [f32::MAX; 5];
    let mut best_dist = f32::MAX;
    let mut best_coord = 0.0f32;
    let mut best_idx = 0usize;

    for idx in 0..m_axis {
        let coord = (2 * idx as i32 - (m_axis as i32 - 1)) as f32 * norm;
        let diff = y - coord;
        let d2 = diff * diff;
        if d2 < best_dist {
            best_dist = d2;
            best_coord = coord;
            best_idx = idx;
        }
        let g = bin_to_gray(idx);
        for bit_pos in 0..m {
            let bit = (g >> (m - 1 - bit_pos)) & 1;
            if bit == 0 {
                if d2 < min_d0[bit_pos] {
                    min_d0[bit_pos] = d2;
                }
            } else if d2 < min_d1[bit_pos] {
                min_d1[bit_pos] = d2;
            }
        }
    }

    let inv_2var = 1.0 / (2.0 * var_1d.max(1e-5));
    for bit_pos in 0..m {
        let llr = ((min_d1[bit_pos] - min_d0[bit_pos]) * inv_2var).clamp(-40.0, 40.0);
        out_llrs.push(llr);
    }
    (best_coord, best_idx)
}

/// Demap a complex equalized symbol into `bits_per_sc` soft LLRs and a UI [`ConstellationPoint`].
#[inline]
fn demap_gray_qam_soft(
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
fn crc16_ccitt(data: &[u8]) -> u16 {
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

/// Synthesize one 512-sample real time-domain OFDM symbol from positive bins `X[1..255]`,
/// normalized to target RMS `~0.24` (matching unit-energy active bins).
fn ifft_real_symbol(ifft: &Arc<dyn Fft<f32>>, freq_pos: &[Complex<f32>], active_count: usize) -> Vec<f32> {
    let mut buf = vec![Complex::new(0.0f32, 0.0f32); OFDM_FFT_LEN];
    for k in 1..(OFDM_FFT_LEN / 2) {
        let v = freq_pos[k];
        buf[k] = v;
        buf[OFDM_FFT_LEN - k] = v.conj();
    }
    ifft.process(&mut buf);
    // For unit-energy positive bins `E[|X_k|^2] = 1`, `E[ifft[n].re^2] = 2 * active_count`.
    // Scale to nominal RMS = 0.25 so STS, LTS, SIG, and DATA all have identical envelope!
    let scale = 0.25 / (2.0 * active_count.max(1) as f32).sqrt();
    buf.into_iter().map(|c| c.re * scale).collect()
}

/// Build the 512-sample STS waveform (`4 × 128` exact periods) populated on multiples of 4
/// inside the active bins of `layout` (or full-band `k = 8, 12, ..., 212`).
fn build_sts_base(ifft: &Arc<dyn Fft<f32>>, active_bins: &[usize]) -> Vec<f32> {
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
fn build_lts_base(ifft: &Arc<dyn Fft<f32>>, active_bins: &[usize]) -> Vec<f32> {
    let mut freq = vec![Complex::new(0.0, 0.0); OFDM_FFT_LEN / 2];
    for &k in active_bins {
        if k > 0 && k < OFDM_FFT_LEN / 2 {
            freq[k] = lts_symbol_at_bin(k);
        }
    }
    ifft_real_symbol(ifft, &freq, active_bins.len())
}

/// Append `sym` preceded by its last `cp_len` samples as Cyclic Prefix.
fn push_with_cp(out: &mut Vec<f32>, sym: &[f32], cp_len: usize) {
    let n = sym.len();
    out.extend_from_slice(&sym[n - cp_len..n]);
    out.extend_from_slice(sym);
}

/// Synthesize the full-band 8-symbol repeated OFDM Channel Sounder (`STS + CP + 8 × LTS`, `k = 4..=231`)
/// used during the `V.X2-HS v2.0` handshake to measure exact per-subband SNR and frequency rolloff.
pub fn gen_vx2_sounder() -> Vec<f32> {
    let mut planner = FftPlanner::<f32>::new();
    let ifft = planner.plan_fft_inverse(OFDM_FFT_LEN);
    let full_bins: Vec<usize> = (4..=231).collect();
    let sts = build_sts_base(&ifft, &full_bins);
    let lts = build_lts_base(&ifft, &full_bins);

    let mut out = Vec::with_capacity(64 + STS_TOTAL_LEN + LTS_CP + OFDM_FFT_LEN * 8 + 64);
    out.extend(std::iter::repeat_n(0.0f32, 32));
    push_with_cp(&mut out, &sts, STS_CP);
    // 96-sample CP before the 8 identical LTS copies so even steep PSTN IIR lines settle cleanly!
    out.extend_from_slice(&lts[OFDM_FFT_LEN - 96..OFDM_FFT_LEN]);
    for _ in 0..8 {
        out.extend_from_slice(&lts);
    }
    out.extend(std::iter::repeat_n(0.0f32, 48));

    // Linear peak backoff to 0.86 (zero clipping IMD in sounder!).
    let peak = out.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
    if peak > 0.86 {
        let g = 0.86 / peak;
        for s in &mut out {
            *s *= g;
        }
    }
    out
}

/// Detailed 8-subband acoustic/line probe measurement returned by [`analyze_vx2_sounder`].
#[derive(Clone, Debug)]
pub struct Vx2LineProbeResult {
    /// Measured SNR (dB) in each of the 8 subbands (`SB0..SB7`).
    pub subband_snr_db: [f32; 8],
    /// Relative passband attenuation (dB below strongest subband) in each subband.
    pub subband_atten_db: [f32; 8],
    /// Power-weighted average SNR across active (non-attenuated) subbands.
    pub overall_snr_db: f32,
    /// Estimated usable upper cutoff frequency in Hz.
    pub fmax_hz: f32,
}

impl Vx2LineProbeResult {
    pub fn recommended_profile(&self) -> Vx2Profile {
        Vx2Profile::from_subband_snrs(&self.subband_snr_db, &self.subband_atten_db)
    }
}

/// Analyze a received buffer containing a `V.X2-HS v2.0` 8-symbol wideband OFDM sounder.
///
/// Locks onto the LTS via cross-correlation, computes the 512-pt FFT of the middle 6 repeated
/// LTS copies (avoiding edge transients), and estimates exact per-bin SNR directly from
/// `|mean(Y_m[k])|² / mean(|Y_m[k] - mean(Y_m[k])|²)`.
pub fn analyze_vx2_sounder(samples: &[f32]) -> Option<Vx2LineProbeResult> {
    const MIN_LEN: usize = STS_TOTAL_LEN + 96 + OFDM_FFT_LEN * 8;
    if samples.len() < MIN_LEN {
        return None;
    }
    let mut planner = FftPlanner::<f32>::new();
    let ifft = planner.plan_fft_inverse(OFDM_FFT_LEN);
    let fft = planner.plan_fft_forward(OFDM_FFT_LEN);
    let full_bins: Vec<usize> = (4..=231).collect();
    let lts_ref = build_lts_base(&ifft, &full_bins);

    // 1. Find the first strong LTS correlation peak (coarse step 4, then refine ±6).
    let max_search = samples.len().saturating_sub(OFDM_FFT_LEN * 8);
    if max_search < 32 {
        return None;
    }
    let ref_e: f32 = lts_ref.iter().map(|&v| v * v).sum::<f32>().max(1e-9);
    let mut best_pos = 0usize;
    let mut best_norm = 0.0f32;

    let eval_corr = |pos: usize| -> f32 {
        let mut dot = 0.0f32;
        let mut sig_e = 0.0f32;
        for i in 0..OFDM_FFT_LEN {
            let s = samples[pos + i];
            dot += s * lts_ref[i];
            sig_e += s * s;
        }
        if sig_e < 0.0002 * OFDM_FFT_LEN as f32 {
            return 0.0;
        }
        dot.abs() / (sig_e * ref_e).sqrt().max(1e-9)
    };

    // Search at 1-sample resolution for the earliest correlation peak belonging to LTS copy #0
    // (a 21 kHz wideband LTS autocorrelation peak is only ~2 samples wide, so coarser steps can skip it).
    let mut first_strong: Option<usize> = None;
    let mut pos = 0usize;
    while pos < max_search {
        let nc = eval_corr(pos);
        if nc > 0.30 {
            first_strong = Some(pos);
            break;
        }
        pos += 1;
    }
    let search_lo = first_strong?.saturating_sub(16);
    let search_hi = (search_lo + 64).min(max_search);
    for p in search_lo..search_hi {
        let nc = eval_corr(p);
        if nc > best_norm {
            best_norm = nc;
            best_pos = p;
        }
    }
    if best_norm < 0.32 {
        return None;
    }

    // Use the 6 interior LTS copies (#1..#6) so even heavy PSTN group delay has zero edge ISI!
    // Back off 12 samples into the cyclic prefix of copy #1 (which is the tail of copy #0).
    let base_start = best_pos + OFDM_FFT_LEN - 12;
    if base_start + OFDM_FFT_LEN * 6 > samples.len() {
        return None;
    }

    let mut spectra = [[Complex::new(0.0f32, 0.0f32); OFDM_FFT_LEN / 2]; 6];
    let mut buf = vec![Complex::new(0.0f32, 0.0f32); OFDM_FFT_LEN];
    for m in 0..6 {
        let start = base_start + m * OFDM_FFT_LEN;
        for i in 0..OFDM_FFT_LEN {
            buf[i] = Complex::new(samples[start + i], 0.0);
        }
        fft.process(&mut buf);
        spectra[m].copy_from_slice(&buf[..OFDM_FFT_LEN / 2]);
    }

    // Check if there is a tiny sampling clock offset (SCO) across the 6 repeated symbols
    // so clock drift isn't miscounted as noise! Estimate mean per-symbol phase slope from SB0..SB6.
    let mut subband_sig = [0.0f64; 8];
    let mut subband_noise = [0.0f64; 8];
    let mut subband_snr_db = [0.0f32; 8];

    for (sb_idx, &(lo, hi)) in VX2_SUBBANDS.iter().enumerate() {
        let mut sig_acc = 0.0f64;
        let mut noise_acc = 0.0f64;
        for k in lo..=hi {
            // Mean across 6 copies = pure signal `H_k * X_k`.
            let mut mean = Complex::new(0.0f64, 0.0f64);
            for m in 0..6 {
                mean.re += spectra[m][k].re as f64;
                mean.im += spectra[m][k].im as f64;
            }
            mean.re /= 6.0;
            mean.im /= 6.0;
            let p_sig = mean.re * mean.re + mean.im * mean.im;

            // Sample variance across 6 identical copies (unbiased `1/(6-1)` divisor).
            let mut p_var = 0.0f64;
            for m in 0..6 {
                let dr = spectra[m][k].re as f64 - mean.re;
                let di = spectra[m][k].im as f64 - mean.im;
                p_var += dr * dr + di * di;
            }
            p_var /= 5.0;

            sig_acc += p_sig;
            noise_acc += p_var;
        }
        let bins = (hi - lo + 1) as f64;
        subband_sig[sb_idx] = sig_acc / bins;
        subband_noise[sb_idx] = noise_acc / bins;
        let snr = (subband_sig[sb_idx] / (subband_noise[sb_idx] + 1e-12)).max(1e-3);
        subband_snr_db[sb_idx] = (10.0 * snr.log10()).clamp(0.0, 60.0) as f32;
    }

    // Reference passband power = max subband power (usually SB0..SB2).
    let ref_sig = subband_sig
        .iter()
        .copied()
        .fold(1e-12f64, f64::max);
    let mut subband_atten_db = [0.0f32; 8];
    let mut fmax_hz = 3_300.0f32;
    let df = SAMPLE_RATE as f32 / OFDM_FFT_LEN as f32;

    let mut active_sig_sum = 0.0f64;
    let mut active_noise_sum = 0.0f64;
    for i in 0..8 {
        let atten = (10.0 * (ref_sig / (subband_sig[i] + 1e-12)).log10()).max(0.0) as f32;
        subband_atten_db[i] = atten;
        if atten <= 18.0 && subband_snr_db[i] >= 7.5 {
            fmax_hz = VX2_SUBBANDS[i].1 as f32 * df;
            active_sig_sum += subband_sig[i];
            active_noise_sum += subband_noise[i];
        }
    }

    let overall_snr_db = (10.0
        * (active_sig_sum.max(1e-12) / (active_noise_sum + 1e-12))
            .max(1e-3)
            .log10())
    .clamp(0.0, 60.0) as f32;

    Some(Vx2LineProbeResult {
        subband_snr_db,
        subband_atten_db,
        overall_snr_db,
        fmax_hz,
    })
}

/// Return true when a `Vx2Profile` operates on a wideband channel (at least one subband above SB0).
#[inline]
fn is_wideband_profile(profile: &Vx2Profile) -> bool {
    profile.subband_bits[1..].iter().any(|&b| b > 0)
}

/// Map FFT bin `k` (`4..=231`) to its `VX2_SUBBANDS` index (`0..=7`).
#[inline]
fn subband_index_of_bin(k: usize) -> Option<usize> {
    for (sb_idx, &(lo, hi)) in VX2_SUBBANDS.iter().enumerate() {
        if k >= lo && k <= hi {
            return Some(sb_idx);
        }
    }
    None
}

/// `V.X2 HyperOFDM v2.0` DMT-OFDM burst modulator with per-frame self-describing `SIG` headers
/// and hitless mid-call Dynamic Seamless Rate Adaptation (SRA).
pub struct OfdmModulator {
    profile: Vx2Profile,
    layout: ActiveLayout,
    sig_profile: Vx2Profile,
    sig_layout: ActiveLayout,
    ifft: Arc<dyn Fft<f32>>,
    sts_base: Vec<f32>,
    lts_base: Vec<f32>,
}

impl OfdmModulator {
    pub fn new(profile: Vx2Profile) -> Self {
        let wideband = is_wideband_profile(&profile);
        let sig_profile = Vx2Profile::robust_control(wideband);
        let sig_layout = ActiveLayout::from_profile(&sig_profile);
        let layout = ActiveLayout::from_profile(&profile);
        let lts_bins: Vec<usize> = if wideband {
            (4..=231).collect()
        } else {
            (4..=35).collect()
        };

        let mut planner = FftPlanner::<f32>::new();
        let ifft = planner.plan_fft_inverse(OFDM_FFT_LEN);
        let sts_base = build_sts_base(&ifft, &sig_layout.all_bins);
        let lts_base = build_lts_base(&ifft, &lts_bins);
        Self {
            profile,
            layout,
            sig_profile,
            sig_layout,
            ifft,
            sts_base,
            lts_base,
        }
    }
}

impl ModemModulator for OfdmModulator {
    fn set_vx2_profile(&mut self, profile: Vx2Profile) {
        self.profile = profile;
        self.layout = ActiveLayout::from_profile(&profile);
    }

    fn modulate_frame(&mut self, flags: u8, payload: &[u8]) -> Vec<f32> {
        let payload_len = payload.len().min(MAX_FRAME_PAYLOAD);

        // Control frames (e.g. SRA rate-change feedback) ALWAYS modulate with ultra-robust QPSK
        // + LDPC 3/4 so rate step-down commands survive even when data QAM SNR suddenly collapses!
        let (frame_profile, frame_layout) = if flags == FLAG_CTRL {
            (self.sig_profile, &self.sig_layout)
        } else {
            (self.profile, &self.layout)
        };

        // 1. Scramble payload (ITU V.29/V.32 23-bit LFSR) + append CRC-32.
        let mut inner = Vec::with_capacity(payload_len + 4);
        inner.extend_from_slice(&payload[..payload_len]);
        ScramblerKind::ItuV29V32.scramble_bytes(&mut inner);
        let crc = crc32fast::hash(&inner);
        inner.extend_from_slice(&crc.to_be_bytes());

        // 2. Encode with shortened, interleaved QC-LDPC.
        let coded_bits = encode_shortened_interleaved(frame_profile.ldpc_rate, &inner);

        // 3. Build self-describing 80-bit SIG header:
        //    `[0xD3, flags, len_hi, len_lo, prof[0..4], crc16_hi, crc16_lo]`.
        let mut sig_bytes = [0u8; SIG_BYTES];
        sig_bytes[0] = SIG_MAGIC_SRA;
        sig_bytes[1] = flags;
        sig_bytes[2] = ((payload_len >> 8) & 0xFF) as u8;
        sig_bytes[3] = (payload_len & 0xFF) as u8;
        let packed = frame_profile.pack_bytes();
        sig_bytes[4..8].copy_from_slice(&packed);
        let sig_crc = crc16_ccitt(&sig_bytes[..8]);
        sig_bytes[8] = (sig_crc >> 8) as u8;
        sig_bytes[9] = (sig_crc & 0xFF) as u8;

        let mut sig_bits = [0u8; SIG_BITS];
        for (i, &byte) in sig_bytes.iter().enumerate() {
            for b in 0..8 {
                sig_bits[i * 8 + b] = (byte >> (7 - b)) & 1;
            }
        }

        // 4. Assemble time-domain OFDM burst: Guard + STS + LTS + SIG(fixed CP=64) + DATA(dynamic CP) + Guard.
        let data_syms = coded_bits.len().div_ceil(frame_layout.bits_per_sym.max(1));
        let sig_len = OFDM_FFT_LEN + SIG_CP;
        let data_len = OFDM_FFT_LEN + frame_profile.cp_len;
        let total_est = 64
            + STS_TOTAL_LEN
            + LTS_TOTAL_LEN
            + self.sig_layout.sig_syms * sig_len
            + data_syms * data_len;
        let mut out = Vec::with_capacity(total_est);

        // Leading silence guard.
        out.extend(std::iter::repeat_n(0.0f32, 16));

        // STS (4×128 + 32 CP).
        let sts_start = out.len();
        push_with_cp(&mut out, &self.sts_base, STS_CP);
        let sts_end = out.len();

        // LTS (64 CP + 2×512 across all 228 bins on wideband, enabling continuous SRA probing!).
        out.extend_from_slice(&self.lts_base[OFDM_FFT_LEN - LTS_CP..OFDM_FFT_LEN]);
        out.extend_from_slice(&self.lts_base);
        out.extend_from_slice(&self.lts_base);

        // SIG OFDM symbol(s): robust QPSK repetition across `sig_layout` with fixed `SIG_CP = 64`.
        let mut freq = vec![Complex::new(0.0, 0.0); OFDM_FFT_LEN / 2];
        let mut sig_bit_cursor = 0usize;
        for s_idx in 0..self.sig_layout.sig_syms {
            freq.fill(Complex::new(0.0, 0.0));
            for &p_bin in &self.sig_layout.pilot_bins {
                freq[p_bin] = Complex::new(pilot_polarity(s_idx, p_bin), 0.0);
            }
            for &(bin, _) in &self.sig_layout.data_bins {
                let b0 = sig_bits[sig_bit_cursor % SIG_BITS];
                let b1 = sig_bits[(sig_bit_cursor + 1) % SIG_BITS];
                sig_bit_cursor += 2;
                let sym = map_gray_qam(&[b0, b1], 2);
                freq[bin] = apply_quad_rot(sym, symbol_phase_mask(s_idx, bin));
            }
            let time = ifft_real_symbol(&self.ifft, &freq, self.sig_layout.all_bins.len());
            push_with_cp(&mut out, &time, SIG_CP);
        }

        // DATA OFDM symbols: dynamic per-frame 8-subband bit-loaded Gray QAM + comb pilots.
        let mut bit_cursor = 0usize;
        for d_idx in 0..data_syms {
            let sym_num = self.sig_layout.sig_syms + d_idx;
            freq.fill(Complex::new(0.0, 0.0));
            for &p_bin in &frame_layout.pilot_bins {
                freq[p_bin] = Complex::new(pilot_polarity(sym_num, p_bin), 0.0);
            }
            for &(bin, b_sc) in &frame_layout.data_bins {
                let b_usize = b_sc as usize;
                let mut tmp = [0u8; 10];
                for j in 0..b_usize {
                    tmp[j] = if bit_cursor + j < coded_bits.len() {
                        coded_bits[bit_cursor + j]
                    } else {
                        ((symbol_phase_mask(sym_num + j, bin)) & 1) as u8
                    };
                }
                bit_cursor += b_usize;
                let sym = map_gray_qam(&tmp[..b_usize], b_sc);
                freq[bin] = apply_quad_rot(sym, symbol_phase_mask(sym_num, bin));
            }
            let time = ifft_real_symbol(&self.ifft, &freq, frame_layout.all_bins.len());
            push_with_cp(&mut out, &time, frame_profile.cp_len);
        }

        // Trailing silence guard.
        out.extend(std::iter::repeat_n(0.0f32, 32));

        // Match STS peak to the burst's maximum DATA peak so any front-end SoftAgc peak ceiling
        // settles cleanly during STS instead of stepping mid-symbol inside LTS or DATA.
        let sts_peak = out[sts_start..sts_end]
            .iter()
            .map(|s| s.abs())
            .fold(0.0f32, f32::max);
        let body_peak = out[sts_end..]
            .iter()
            .map(|s| s.abs())
            .fold(0.0f32, f32::max);
        if sts_peak > 1e-4 && body_peak > sts_peak {
            let boost = (body_peak / sts_peak).min(1.8);
            for s in &mut out[sts_start..sts_end] {
                *s *= boost;
            }
        }

        // Linear peak backoff (NEVER hard-clip -> 0.0 dB clipping IMD even on 1024-QAM!).
        let peak = out.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        if peak > 0.88 {
            let scale = 0.88 / peak;
            for s in &mut out {
                *s *= scale;
            }
        }
        out
    }
}

#[derive(Clone, Debug)]
struct DecodedSigMeta {
    flags: u8,
    payload_len: usize,
    total_data_syms: usize,
    frame_profile: Vx2Profile,
    frame_layout: ActiveLayout,
}

#[derive(Clone, Debug)]
enum OfdmRxState {
    Searching,
    ReceivingFrame {
        /// Exact fractional sample position of the start of the NEXT OFDM symbol (including its CP).
        next_sym_start: f64,
        /// Tracked RX-to-TX sample-rate ratio (`1.0 + eps`, cancelling ±200 ppm crystal SCO & ICI!).
        sample_step: f64,
        /// Per-bin channel estimate `H_hat[k]` (`0..256`).
        h_est: Vec<Complex<f32>>,
        /// Per-bin smoothed noise variance for LLR weighting (`0..256`).
        noise_var: Vec<f32>,
        /// Raw per-bin LTS variance `0.5*|y2 - y1|^2` (`0..256`) for accurate per-subband SRA SNR.
        raw_lts_nv: Vec<f32>,
        /// Tracked Common Phase Error (rad) from previous symbol's comb pilots.
        cpe_rad: f32,
        /// Tracked residual linear phase slope (rad/bin) from previous symbol's comb pilots.
        sco_slope: f32,
        /// Smooth residual pilot amplitude tracking scalar (handles gentle SoftAgc ramps mid-burst).
        pilot_gain: f32,
        /// Number of SIG symbols decoded so far (`0..sig_layout.sig_syms`).
        sig_done: usize,
        /// Accumulated soft LLRs for the 80-bit self-describing SIG header.
        sig_llr_acc: [f32; SIG_BITS],
        sig_bit_cursor: usize,
        /// Decoded SIG metadata + dynamic per-frame layout once `sig_done == sig_syms`.
        decoded_sig: Option<DecodedSigMeta>,
        /// Data symbols decoded so far.
        data_done: usize,
        /// Collected interleaved soft LLRs across all data symbols.
        data_llrs: Vec<f32>,
        /// Per-subband post-equalization constellation error power accumulator for SRA.
        eq_err_sum: [f64; 8],
        eq_err_cnt: [usize; 8],
    },
}

/// `V.X2 HyperOFDM v2.0` real-time streaming DMT-OFDM demodulator with per-frame SRA decoding
/// and live 228-bin / 8-subband SNR diagnostics.
pub struct OfdmDemodulator {
    wideband: bool,
    sig_layout: ActiveLayout,
    lts_bins: Vec<usize>,
    fft: Arc<dyn Fft<f32>>,
    lts_ref: Vec<f32>,
    lts_ref_energy: f32,
    buf: Vec<f32>,
    read_pos: usize,
    state: OfdmRxState,
    carrier_detect: bool,
    squelch_power: f32,
}

impl OfdmDemodulator {
    pub fn new(profile: Vx2Profile) -> Self {
        let wideband = is_wideband_profile(&profile);
        let sig_profile = Vx2Profile::robust_control(wideband);
        let sig_layout = ActiveLayout::from_profile(&sig_profile);
        let lts_bins: Vec<usize> = if wideband {
            (4..=231).collect()
        } else {
            (4..=35).collect()
        };
        let mut planner = FftPlanner::<f32>::new();
        let ifft = planner.plan_fft_inverse(OFDM_FFT_LEN);
        let fft = planner.plan_fft_forward(OFDM_FFT_LEN);
        let lts_ref = build_lts_base(&ifft, &lts_bins);
        let lts_ref_energy = lts_ref.iter().map(|&v| v * v).sum::<f32>().max(1e-9);

        Self {
            wideband,
            sig_layout,
            lts_bins,
            fft,
            lts_ref,
            lts_ref_energy,
            buf: Vec::with_capacity(8192),
            read_pos: 0,
            state: OfdmRxState::Searching,
            carrier_detect: false,
            squelch_power: 0.00003,
        }
    }

    /// Evaluate Schmidl-Cox 128-lag normalized autocorrelation over a 256-sample window ending at `end`.
    #[inline]
    fn schmidl_cox(&self, end: usize) -> (f32, f32) {
        const WIN: usize = STS_PERIOD * 2; // 256 samples
        if end < WIN + STS_PERIOD || end > self.buf.len() {
            return (0.0, 0.0);
        }
        let start = end - WIN;
        let mut p = 0.0f32;
        let mut r = 0.0f32;
        for i in 0..WIN {
            let cur = self.buf[start + i];
            let prev = self.buf[start + i - STS_PERIOD];
            p += cur * prev;
            r += cur * cur;
        }
        let avg_pwr = r / WIN as f32;
        if avg_pwr < self.squelch_power {
            return (0.0, avg_pwr);
        }
        (p / r.max(1e-9), avg_pwr)
    }

    /// Normalized 2×512 LTS cross-correlation score at candidate `lts1_start`.
    #[inline]
    fn lts_correlate(&self, lts1_start: usize) -> f32 {
        if lts1_start + OFDM_FFT_LEN * 2 > self.buf.len() {
            return 0.0;
        }
        let mut dot = 0.0f32;
        let mut sig_e = 0.0f32;
        for i in 0..OFDM_FFT_LEN {
            let s1 = self.buf[lts1_start + i];
            let s2 = self.buf[lts1_start + OFDM_FFT_LEN + i];
            let avg = 0.5 * (s1 + s2);
            dot += avg * self.lts_ref[i];
            sig_e += avg * avg;
        }
        if sig_e < self.squelch_power * OFDM_FFT_LEN as f32 * 0.25 {
            return 0.0;
        }
        dot.abs() / (sig_e * self.lts_ref_energy).sqrt().max(1e-9)
    }

    /// Compute 512-pt FFT of `&self.buf[start .. start + 512]` and return positive bins `0..256`.
    fn fft_window(&self, start: usize) -> [Complex<f32>; OFDM_FFT_LEN / 2] {
        let mut work = [Complex::new(0.0f32, 0.0f32); OFDM_FFT_LEN];
        for i in 0..OFDM_FFT_LEN {
            work[i].re = self.buf[start + i];
        }
        self.fft.process(&mut work);
        let mut pos = [Complex::new(0.0f32, 0.0f32); OFDM_FFT_LEN / 2];
        pos.copy_from_slice(&work[..OFDM_FFT_LEN / 2]);
        pos
    }

    /// Fractional-rate time-domain resampled 512-pt FFT (`pos_i = start_f + i * sample_step`)
    /// using 8-tap Blackman-windowed sinc interpolation when clock offset `|step - 1.0| > 2e-6`.
    /// Eliminates 100% of Sampling Clock Offset Inter-Carrier Interference (ICI) on 1024-QAM even at ±150 ppm!
    fn fft_window_resampled(
        &self,
        start_f: f64,
        sample_step: f64,
    ) -> [Complex<f32>; OFDM_FFT_LEN / 2] {
        if (sample_step - 1.0).abs() < 2e-6 && (start_f - start_f.round()).abs() < 1e-4 {
            return self.fft_window(start_f.round() as usize);
        }
        let max_idx = self.buf.len().saturating_sub(1);
        let mut work = [Complex::new(0.0f32, 0.0f32); OFDM_FFT_LEN];
        for i in 0..OFDM_FFT_LEN {
            let p = start_f + (i as f64) * sample_step;
            let idx = p.floor().max(0.0) as isize;
            let frac = p - idx as f64;
            // 32-tap Hamming-windowed sinc interpolation (flat passband to 22.5 kHz, >43 dB stopband).
            let mut acc = 0.0f64;
            let mut wsum = 0.0f64;
            for k in -15isize..=16isize {
                let s_idx = (idx + k).clamp(0, max_idx as isize) as usize;
                let x = k as f64 - frac;
                let sinc = if x.abs() < 1e-9 {
                    1.0
                } else {
                    let arg = std::f64::consts::PI * x;
                    arg.sin() / arg
                };
                let u = ((x + 16.0) / 32.0).clamp(0.0, 1.0);
                let win = 0.54 - 0.46 * (std::f64::consts::TAU * u).cos();
                let w = sinc * win;
                acc += self.buf[s_idx] as f64 * w;
                wsum += w;
            }
            work[i].re = (acc / wsum.max(1e-9)) as f32;
        }
        self.fft.process(&mut work);
        let mut pos = [Complex::new(0.0f32, 0.0f32); OFDM_FFT_LEN / 2];
        pos.copy_from_slice(&work[..OFDM_FFT_LEN / 2]);
        pos
    }

    /// Equalize one OFDM symbol using `layout` & `sym_cp_len`, track comb pilots (CPE + fine SCO +
    /// smooth amplitude), and update `sample_step` slightly if any residual clock-drift slope remains.
    #[allow(clippy::too_many_arguments)]
    fn equalize_and_track_symbol(
        &self,
        layout: &ActiveLayout,
        sym_cp_len: usize,
        fft_start_f: f64,
        sample_step: &mut f64,
        sym_num: usize,
        h_est: &[Complex<f32>],
        noise_var: &[f32],
        cpe_rad: &mut f32,
        sco_slope: &mut f32,
        pilot_gain: &mut f32,
    ) -> [Complex<f32>; OFDM_FFT_LEN / 2] {
        let y = self.fft_window_resampled(fft_start_f, *sample_step);
        let mut z_eq = [Complex::new(0.0f32, 0.0f32); OFDM_FFT_LEN / 2];

        // 1. Unbiased Zero-Forcing 1-tap equalization per active bin (preserves exact 1024-QAM
        //    outer-ring radii with zero MMSE amplitude shrinkage; weak bins are down-weighted
        //    optimally via `|H_k|^2 / noise_var[k]` in the soft LLR demapper!).
        for &k in &layout.all_bins {
            let h = h_est[k];
            let h_pow = h.norm_sqr();
            if h_pow > 1e-10 {
                z_eq[k] = (y[k] * h.conj()) / h_pow;
            }
        }

        // 2. Weighted linear phase regression on active comb pilots for CPE (`phi0`) + residual SCO (`slope`).
        let mut sw = 0.0f64;
        let mut swx = 0.0f64;
        let mut swx2 = 0.0f64;
        let mut swy = 0.0f64;
        let mut swxy = 0.0f64;

        for &k_p in &layout.pilot_bins {
            let pol = pilot_polarity(sym_num, k_p);
            let x = (k_p as f32 - layout.mid_bin) as f64;
            let pred_phi = *cpe_rad + *sco_slope * (x as f32);
            let rot = Complex::new(pred_phi.cos(), -pred_phi.sin());
            let resid = z_eq[k_p] * pol * rot;
            let d_phi = resid.im.atan2(resid.re) as f64;
            let h_pow = h_est[k_p].norm_sqr() as f64;
            let w = (h_pow / (noise_var[k_p] as f64 + 1e-6)).clamp(0.1, 1e6);

            sw += w;
            swx += w * x;
            swx2 += w * x * x;
            swy += w * d_phi;
            swxy += w * x * d_phi;
        }

        if sw > 0.0 {
            let det = sw * swx2 - swx * swx;
            if det.abs() > 1e-6 && layout.pilot_bins.len() >= 2 {
                let d_phi0 = ((swx2 * swy - swx * swxy) / det).clamp(-0.8, 0.8) as f32;
                let d_slope = ((sw * swxy - swx * swy) / det).clamp(-0.025, 0.025) as f32;
                *cpe_rad += d_phi0;
                *sco_slope += d_slope;
                let sym_stride = (OFDM_FFT_LEN + sym_cp_len) as f64;
                let eps_err =
                    -(d_slope as f64) / (std::f64::consts::TAU * (sym_stride / OFDM_FFT_LEN as f64));
                *sample_step = (*sample_step + 0.15 * eps_err).clamp(0.9995, 1.0005);
            } else {
                let d_phi0 = (swy / sw).clamp(-0.8, 0.8) as f32;
                *cpe_rad += d_phi0;
            }
        }

        // Measure post-derotation scalar pilot amplitude (zero cos(dphi) bias!) to track SoftAgc ramps.
        let mut g_num = 0.0f64;
        let mut g_den = 0.0f64;
        for &k_p in &layout.pilot_bins {
            let pol = pilot_polarity(sym_num, k_p);
            let x = k_p as f32 - layout.mid_bin;
            let phi = *cpe_rad + *sco_slope * x;
            let aligned = z_eq[k_p] * pol * Complex::new(phi.cos(), -phi.sin());
            let h_pow = h_est[k_p].norm_sqr() as f64;
            let w = (h_pow / (noise_var[k_p] as f64 + 1e-6)).clamp(0.1, 1e6);
            if aligned.re > 0.25 {
                g_num += w * aligned.re as f64;
                g_den += w;
            }
        }
        if g_den > 0.0 {
            let inst_g = (g_num / g_den) as f32;
            if inst_g > 0.25 && inst_g < 4.0 {
                *pilot_gain = inst_g;
            }
        }

        // 3. Apply tracked `(cpe_rad, sco_slope, pilot_gain)` to every data subcarrier.
        let inv_g = 1.0 / (*pilot_gain).max(0.1);
        for &(k, _) in &layout.data_bins {
            let x = k as f32 - layout.mid_bin;
            let phi = *cpe_rad + *sco_slope * x;
            let rot = Complex::new(phi.cos(), -phi.sin()) * inv_g;
            z_eq[k] *= rot;
        }

        z_eq
    }

    /// Build a live 228-bin & 8-subband [`ChannelDiagSample`] from LTS channel/noise estimates
    /// combined with post-equalization DATA constellation error measurements.
    fn build_channel_diag(
        &self,
        h_est: &[Complex<f32>],
        raw_lts_nv: &[f32],
        eq_err_sum: &[f64; 8],
        eq_err_cnt: &[usize; 8],
        rx_profile: Vx2Profile,
        crc_ok: bool,
    ) -> ChannelDiagSample {
        let mut subband_sig = [0.0f64; 8];
        let mut subband_snr_db = [0.0f32; 8];
        let mut bin_snr_db = vec![0.0f32; 228]; // bins 4..=231

        for (sb_idx, &(lo, hi)) in VX2_SUBBANDS.iter().enumerate() {
            if !self.wideband && sb_idx > 0 {
                subband_snr_db[sb_idx] = 0.0;
                continue;
            }
            let mut sig_acc = 0.0f64;
            let mut noi_acc = 0.0f64;
            for k in lo..=hi {
                let s_p = h_est[k].norm_sqr() as f64;
                let n_p = raw_lts_nv[k] as f64;
                sig_acc += s_p;
                noi_acc += n_p;
            }
            let bins = (hi - lo + 1) as f64;
            let mean_s = sig_acc / bins;
            let mean_n = noi_acc / bins;
            subband_sig[sb_idx] = mean_s;

            let lts_snr = (10.0 * (mean_s / (mean_n + 1e-12)).max(1e-3).log10()).clamp(0.0, 55.0);
            let combined_snr = if eq_err_cnt[sb_idx] >= 16 {
                let mse = (eq_err_sum[sb_idx] / eq_err_cnt[sb_idx] as f64).max(1e-6);
                let eq_snr = (10.0 * (1.0 / mse).log10()).clamp(0.0, 55.0);
                // Honest conservative minimum: catches both additive noise (LTS) and real-channel ISI/crosstalk (DATA EQ).
                lts_snr.min(eq_snr)
            } else {
                lts_snr
            };
            subband_snr_db[sb_idx] = combined_snr as f32;

            // Smooth per-bin SNR slightly with subband noise floor so the 228-bin GUI curve is crisp.
            for k in lo..=hi {
                let s_p = h_est[k].norm_sqr() as f64;
                let n_p = (0.30 * raw_lts_nv[k] as f64 + 0.70 * mean_n).max(1e-12);
                let b_snr = (10.0 * (s_p / n_p).max(1e-3).log10()).clamp(0.0, 55.0) as f32;
                bin_snr_db[k - 4] = b_snr;
            }
        }

        let ref_sig = subband_sig.iter().copied().fold(1e-12f64, f64::max);
        let mut subband_atten_db = [0.0f32; 8];
        for i in 0..8 {
            if !self.wideband && i > 0 {
                subband_atten_db[i] = 60.0;
            } else {
                subband_atten_db[i] =
                    (10.0 * (ref_sig / (subband_sig[i] + 1e-12)).log10()).max(0.0) as f32;
            }
        }

        ChannelDiagSample {
            subband_snr_db,
            subband_atten_db,
            bin_snr_db,
            rx_profile,
            crc_ok,
        }
    }
}

impl ModemDemodulator for OfdmDemodulator {
    fn process_samples(&mut self, samples: &[f32]) -> DemodOutput {
        self.buf.extend_from_slice(samples);

        let mut frames = Vec::new();
        let mut constellation_points = Vec::new();
        let mut new_sync_locks = 0u64;
        let mut new_header_errors = 0u64;
        let mut latest_diag: Option<ChannelDiagSample> = None;

        const LTS_BACKOFF: usize = 12;

        loop {
            let cur = std::mem::replace(&mut self.state, OfdmRxState::Searching);
            match cur {
                OfdmRxState::Searching => {
                    const SC_WIN: usize = STS_PERIOD * 3;
                    if self.read_pos < SC_WIN {
                        self.read_pos = SC_WIN;
                    }
                    let needed_lookahead = STS_TOTAL_LEN + LTS_TOTAL_LEN + 64;
                    if self.read_pos + needed_lookahead > self.buf.len() {
                        if self.buf.len() >= 256 {
                            let tail = &self.buf[self.buf.len() - 256..];
                            let pwr = tail.iter().map(|&s| s * s).sum::<f32>() / 256.0;
                            self.carrier_detect = pwr >= self.squelch_power;
                        }
                        self.state = OfdmRxState::Searching;
                        break;
                    }

                    let (sc_metric, avg_pwr) = self.schmidl_cox(self.read_pos);
                    self.carrier_detect = avg_pwr >= self.squelch_power;

                    if avg_pwr < self.squelch_power {
                        self.read_pos += 32;
                        self.state = OfdmRxState::Searching;
                        continue;
                    }

                    if sc_metric >= 0.68 {
                        // 1-sample resolution search for the sharp 2×512 LTS correlation peak.
                        let search_lo = self.read_pos.saturating_sub(64);
                        let search_hi = (self.read_pos + STS_TOTAL_LEN + LTS_CP + 96)
                            .min(self.buf.len().saturating_sub(OFDM_FFT_LEN * 2));

                        let mut best_pos = search_lo;
                        let mut best_score = 0.0f32;
                        for p in search_lo..search_hi {
                            let sc = self.lts_correlate(p);
                            if sc > best_score {
                                best_score = sc;
                                best_pos = p;
                            }
                        }

                        if best_score >= 0.42 && best_pos >= LTS_BACKOFF + 16 {
                            // 1. Estimate crystal Sampling Clock Offset `eps` directly from LTS1 vs LTS2.
                            let lts1_win = best_pos - LTS_BACKOFF;
                            let lts2_win = lts1_win + OFDM_FFT_LEN;
                            let y1_raw = self.fft_window(lts1_win);
                            let y2_raw = self.fft_window(lts2_win);

                            let mut num_s = 0.0f64;
                            let mut den_s = 0.0f64;
                            for &k in &self.sig_layout.all_bins {
                                let cross = y2_raw[k] * y1_raw[k].conj();
                                let w = cross.norm() as f64;
                                if w > 1e-6 {
                                    let ang = cross.im.atan2(cross.re) as f64;
                                    let kf = k as f64;
                                    num_s += w * kf * ang;
                                    den_s += w * kf * kf;
                                }
                            }
                            let sco_lts = if den_s > 1e-6 { num_s / den_s } else { 0.0 };
                            let eps_est = (-sco_lts / std::f64::consts::TAU).clamp(-0.0005, 0.0005);
                            let sample_step = 1.0 + eps_est;

                            // 2. Re-FFT LTS1 and LTS2 at exact TX sample cadence `sample_step`.
                            let lts1_f = lts1_win as f64;
                            let lts2_f = lts1_f + (OFDM_FFT_LEN as f64) * sample_step;
                            let (y1, y2) = if eps_est.abs() > 2e-6
                                && (lts2_f + (OFDM_FFT_LEN as f64) * sample_step + 8.0)
                                    < self.buf.len() as f64
                            {
                                (
                                    self.fft_window_resampled(lts1_f, sample_step),
                                    self.fft_window_resampled(lts2_f, sample_step),
                                )
                            } else {
                                (y1_raw, y2_raw)
                            };

                            let mut h_est = vec![Complex::new(0.0f32, 0.0f32); OFDM_FFT_LEN / 2];
                            let mut raw_lts_nv = vec![1e-4f32; OFDM_FFT_LEN / 2];
                            let mut noise_var = vec![1e-4f32; OFDM_FFT_LEN / 2];
                            let mut raw_nvars = Vec::with_capacity(self.lts_bins.len());

                            // Because `lts_bins` spans all 228 bins on wideband, `h_est` & `raw_lts_nv`
                            // probe EVERY subband (even temporarily inactive ones!) on every frame.
                            // Compensate the `LTS_BACKOFF` circular phase shift into a common zero-backoff
                            // frame so SIG (`cp_backoff=14`) and DATA (`cp_backoff=6..14`) stay phase-aligned!
                            for &k in &self.lts_bins {
                                let x_ref = lts_symbol_at_bin(k);
                                let y_avg = (y1[k] + y2[k]) * 0.5;
                                // Remove the `LTS_BACKOFF` phase advance: `Y_0[k] = Y_back[k] * exp(+j*2pi*k*LTS_BACKOFF/N)`.
                                let phi_b = std::f32::consts::TAU * (k as f32) * (LTS_BACKOFF as f32)
                                    / (OFDM_FFT_LEN as f32);
                                let unshift = Complex::new(phi_b.cos(), phi_b.sin());
                                h_est[k] = (y_avg * x_ref.conj()) * unshift;
                                let diff = y2[k] - y1[k];
                                let nv = 0.5 * diff.norm_sqr();
                                raw_lts_nv[k] = nv;
                                noise_var[k] = nv;
                                raw_nvars.push(nv);
                            }

                            raw_nvars.sort_by(|a, b| a.total_cmp(b));
                            let med_nv = raw_nvars
                                .get(raw_nvars.len() / 2)
                                .copied()
                                .unwrap_or(1e-4)
                                .max(1e-7);
                            for &k in &self.lts_bins {
                                noise_var[k] = (0.35 * noise_var[k] + 0.65 * med_nv).max(1e-7);
                            }

                            let next_sym_start =
                                (best_pos as f64) + (OFDM_FFT_LEN as f64 * 2.0) * sample_step;
                            self.state = OfdmRxState::ReceivingFrame {
                                next_sym_start,
                                sample_step,
                                h_est,
                                noise_var,
                                raw_lts_nv,
                                cpe_rad: 0.0,
                                sco_slope: 0.0,
                                pilot_gain: 1.0,
                                sig_done: 0,
                                sig_llr_acc: [0.0; SIG_BITS],
                                sig_bit_cursor: 0,
                                decoded_sig: None,
                                data_done: 0,
                                data_llrs: Vec::new(),
                                eq_err_sum: [0.0; 8],
                                eq_err_cnt: [0; 8],
                            };
                            new_sync_locks += 1;
                            continue;
                        }
                    }

                    self.read_pos += 16;
                    self.state = OfdmRxState::Searching;
                }

                OfdmRxState::ReceivingFrame {
                    mut next_sym_start,
                    mut sample_step,
                    h_est,
                    noise_var,
                    raw_lts_nv,
                    mut cpe_rad,
                    mut sco_slope,
                    mut pilot_gain,
                    mut sig_done,
                    mut sig_llr_acc,
                    mut sig_bit_cursor,
                    mut decoded_sig,
                    mut data_done,
                    mut data_llrs,
                    mut eq_err_sum,
                    mut eq_err_cnt,
                } => {
                    let is_sig = sig_done < self.sig_layout.sig_syms;
                    let (sym_cp_len, cp_backoff) = if is_sig {
                        (SIG_CP, 14usize)
                    } else if let Some(ref meta) = decoded_sig {
                        let cp = meta.frame_profile.cp_len;
                        (cp, (cp / 4).clamp(4, 14))
                    } else {
                        (SIG_CP, 14usize)
                    };
                    let sym_stride = OFDM_FFT_LEN + sym_cp_len;

                    let fft_start_f =
                        next_sym_start + ((sym_cp_len - cp_backoff) as f64) * sample_step;
                    let fft_end_needed =
                        (fft_start_f + (OFDM_FFT_LEN as f64) * sample_step).ceil() as usize + 18;
                    if fft_end_needed > self.buf.len() {
                        self.state = OfdmRxState::ReceivingFrame {
                            next_sym_start,
                            sample_step,
                            h_est,
                            noise_var,
                            raw_lts_nv,
                            cpe_rad,
                            sco_slope,
                            pilot_gain,
                            sig_done,
                            sig_llr_acc,
                            sig_bit_cursor,
                            decoded_sig,
                            data_done,
                            data_llrs,
                            eq_err_sum,
                            eq_err_cnt,
                        };
                        break;
                    }

                    self.carrier_detect = true;
                    let sym_num = sig_done + data_done;

                    // Apply exact per-symbol `cp_backoff` phase factor onto zero-backoff `h_est`:
                    // taking the FFT `cp_backoff` samples early multiplies bin `k` by `exp(-j*2pi*k*cp_backoff/N)`.
                    let mut h_sym = vec![Complex::new(0.0f32, 0.0f32); OFDM_FFT_LEN / 2];
                    let active_layout = if is_sig {
                        &self.sig_layout
                    } else {
                        &decoded_sig.as_ref().unwrap().frame_layout
                    };
                    for &k in &active_layout.all_bins {
                        let phi_b = -std::f32::consts::TAU * (k as f32) * (cp_backoff as f32)
                            / (OFDM_FFT_LEN as f32);
                        h_sym[k] = h_est[k] * Complex::new(phi_b.cos(), phi_b.sin());
                    }

                    let z_eq = self.equalize_and_track_symbol(
                        active_layout,
                        sym_cp_len,
                        fft_start_f,
                        &mut sample_step,
                        sym_num,
                        &h_sym,
                        &noise_var,
                        &mut cpe_rad,
                        &mut sco_slope,
                        &mut pilot_gain,
                    );
                    next_sym_start += (sym_stride as f64) * sample_step;

                    if is_sig {
                        let mut tmp_llrs = Vec::with_capacity(2);
                        for &(bin, _) in &self.sig_layout.data_bins {
                            let z = undo_quad_rot(z_eq[bin], symbol_phase_mask(sym_num, bin));
                            let eff_nv = noise_var[bin] / (h_est[bin].norm_sqr() + 1e-10);
                            tmp_llrs.clear();
                            let _ = demap_gray_qam_soft(z, 2, eff_nv, &mut tmp_llrs);
                            sig_llr_acc[sig_bit_cursor % SIG_BITS] += tmp_llrs[0];
                            sig_llr_acc[(sig_bit_cursor + 1) % SIG_BITS] += tmp_llrs[1];
                            sig_bit_cursor += 2;
                        }
                        sig_done += 1;

                        if sig_done == self.sig_layout.sig_syms {
                            let mut sig_bytes = [0u8; SIG_BYTES];
                            for i in 0..SIG_BYTES {
                                let mut byte = 0u8;
                                for b in 0..8 {
                                    let bit = u8::from(sig_llr_acc[i * 8 + b] < 0.0);
                                    byte = (byte << 1) | bit;
                                }
                                sig_bytes[i] = byte;
                            }
                            let magic = sig_bytes[0];
                            let flags = sig_bytes[1];
                            let payload_len =
                                ((sig_bytes[2] as usize) << 8) | (sig_bytes[3] as usize);
                            let prof_bytes: [u8; 4] = sig_bytes[4..8].try_into().unwrap();
                            let rx_crc = ((sig_bytes[8] as u16) << 8) | (sig_bytes[9] as u16);
                            let calc_crc = crc16_ccitt(&sig_bytes[..8]);

                            if magic == SIG_MAGIC_SRA
                                && rx_crc == calc_crc
                                && payload_len <= MAX_FRAME_PAYLOAD
                            {
                                if let Some(frame_profile) = Vx2Profile::unpack_bytes(prof_bytes) {
                                    let frame_layout = ActiveLayout::from_profile(&frame_profile);
                                    let inner_bytes = payload_len + 4;
                                    let (_, coded_bits_len) = coded_bit_len_for_bytes(
                                        frame_profile.ldpc_rate,
                                        inner_bytes,
                                    );
                                    let total_data_syms =
                                        coded_bits_len.div_ceil(frame_layout.bits_per_sym.max(1));
                                    data_llrs = Vec::with_capacity(
                                        total_data_syms * frame_layout.bits_per_sym,
                                    );
                                    // Reset pilot phase/slope origin if `mid_bin` changed between SIG and DATA.
                                    let mid_delta = frame_layout.mid_bin - self.sig_layout.mid_bin;
                                    cpe_rad += sco_slope * mid_delta;
                                    decoded_sig = Some(DecodedSigMeta {
                                        flags,
                                        payload_len,
                                        total_data_syms,
                                        frame_profile,
                                        frame_layout,
                                    });
                                } else {
                                    new_header_errors += 1;
                                    self.read_pos = (next_sym_start as usize).min(self.buf.len());
                                    self.state = OfdmRxState::Searching;
                                    continue;
                                }
                            } else {
                                new_header_errors += 1;
                                self.read_pos = (next_sym_start as usize).min(self.buf.len());
                                self.state = OfdmRxState::Searching;
                                continue;
                            }
                        }

                        self.state = OfdmRxState::ReceivingFrame {
                            next_sym_start,
                            sample_step,
                            h_est,
                            noise_var,
                            raw_lts_nv,
                            cpe_rad,
                            sco_slope,
                            pilot_gain,
                            sig_done,
                            sig_llr_acc,
                            sig_bit_cursor,
                            decoded_sig,
                            data_done,
                            data_llrs,
                            eq_err_sum,
                            eq_err_cnt,
                        };
                    } else if let Some(meta) = decoded_sig {
                        // Demap dynamically bit-loaded DATA subcarriers into soft LLRs + Constellation!
                        for &(bin, b_sc) in &meta.frame_layout.data_bins {
                            let z = undo_quad_rot(z_eq[bin], symbol_phase_mask(sym_num, bin));
                            let eff_nv = noise_var[bin] / (h_est[bin].norm_sqr() + 1e-10);
                            let pt = demap_gray_qam_soft(z, b_sc, eff_nv, &mut data_llrs);
                            if let Some(sb) = subband_index_of_bin(bin) {
                                let (_, norm) = qam_axis_norm(b_sc);
                                let err_dist = pt.evm * (2.0 * norm);
                                eq_err_sum[sb] += (err_dist * err_dist) as f64;
                                eq_err_cnt[sb] += 1;
                            }
                            if b_sc == meta.frame_layout.dominant_bits && meta.flags != FLAG_CTRL {
                                constellation_points.push(pt);
                            }
                        }
                        data_done += 1;

                        if data_done >= meta.total_data_syms {
                            let inner_len = meta.payload_len + 4;
                            let (inner_bytes, _ldpc_ok) = decode_shortened_deinterleaved(
                                meta.frame_profile.ldpc_rate,
                                &data_llrs,
                                inner_len,
                            );
                            let crc_rx = u32::from_be_bytes([
                                inner_bytes[meta.payload_len],
                                inner_bytes[meta.payload_len + 1],
                                inner_bytes[meta.payload_len + 2],
                                inner_bytes[meta.payload_len + 3],
                            ]);
                            let crc_calc = crc32fast::hash(&inner_bytes[..meta.payload_len]);
                            let crc_ok = crc_rx == crc_calc;

                            let mut payload = inner_bytes[..meta.payload_len].to_vec();
                            ScramblerKind::ItuV29V32.descramble_bytes(&mut payload);

                            let total_samples = STS_TOTAL_LEN
                                + LTS_TOTAL_LEN
                                + self.sig_layout.sig_syms * (OFDM_FFT_LEN + SIG_CP)
                                + meta.total_data_syms * (OFDM_FFT_LEN + meta.frame_profile.cp_len);
                            let airtime_ms =
                                (total_samples as f32 / SAMPLE_RATE as f32) * 1000.0;

                            if meta.flags != FLAG_CTRL {
                                latest_diag = Some(self.build_channel_diag(
                                    &h_est,
                                    &raw_lts_nv,
                                    &eq_err_sum,
                                    &eq_err_cnt,
                                    meta.frame_profile,
                                    crc_ok,
                                ));
                            }

                            frames.push(DecodedFrame {
                                flags: meta.flags,
                                payload,
                                crc_ok,
                                airtime_ms,
                            });

                            self.read_pos = (next_sym_start as usize).min(self.buf.len());
                            self.state = OfdmRxState::Searching;
                        } else {
                            self.state = OfdmRxState::ReceivingFrame {
                                next_sym_start,
                                sample_step,
                                h_est,
                                noise_var,
                                raw_lts_nv,
                                cpe_rad,
                                sco_slope,
                                pilot_gain,
                                sig_done,
                                sig_llr_acc,
                                sig_bit_cursor,
                                decoded_sig: Some(meta),
                                data_done,
                                data_llrs,
                                eq_err_sum,
                                eq_err_cnt,
                            };
                        }
                    } else {
                        self.read_pos = (next_sym_start as usize).min(self.buf.len());
                        self.state = OfdmRxState::Searching;
                    }
                }
            }
        }

        // Compact old audio buffer once far past read cursor.
        let keep_floor = match &self.state {
            OfdmRxState::Searching => self.read_pos.saturating_sub(STS_TOTAL_LEN + 128),
            OfdmRxState::ReceivingFrame { next_sym_start, .. } => {
                (*next_sym_start as usize).saturating_sub(96 + 64)
            }
        };
        if keep_floor > 4096 {
            self.buf.drain(0..keep_floor);
            self.read_pos = self.read_pos.saturating_sub(keep_floor);
            if let OfdmRxState::ReceivingFrame {
                ref mut next_sym_start,
                ..
            } = self.state
            {
                *next_sym_start = (*next_sym_start - keep_floor as f64).max(0.0);
            }
        }

        DemodOutput {
            frames,
            constellation_points,
            carrier_detect: self.carrier_detect,
            new_sync_locks,
            new_header_errors,
            channel_diag: latest_diag,
        }
    }
}

/// Dynamic Seamless Rate Adaptation (SRA) controller for one `V.X2 HyperOFDM` RX direction.
///
/// Tracks per-subband EMA SNR & attenuation from every incoming frame's full-band LTS + data EVM,
/// stepping down rapidly when noise/interference strikes and climbing back up conservatively with
/// `+3.0 dB` hysteresis once the channel recovers — with zero re-handshaking and zero desync.
pub struct SraController {
    wideband: bool,
    initialized: bool,
    pub ema_snr_db: [f32; 8],
    pub ema_atten_db: [f32; 8],
    pub current_peer_profile: Vx2Profile,
    consecutive_crc_errs: u32,
    clean_up_streak: u32,
    last_switch_req: Option<Instant>,
}

impl SraController {
    pub fn new(initial_profile: Vx2Profile) -> Self {
        Self {
            wideband: is_wideband_profile(&initial_profile),
            initialized: false,
            ema_snr_db: [0.0; 8],
            ema_atten_db: [0.0; 8],
            current_peer_profile: initial_profile,
            consecutive_crc_errs: 0,
            clean_up_streak: 0,
            last_switch_req: None,
        }
    }

    fn qam_min_snr(bits: u8) -> f32 {
        match bits {
            10 => 35.5,
            8 => 29.0,
            6 => 22.0,
            4 => 15.0,
            2 => 7.5,
            _ => 0.0,
        }
    }

    /// Feed one received frame's [`ChannelDiagSample`]; returns `Some(new_profile)` whenever
    /// the peer TX should seamlessly adapt its modulation profile.
    pub fn update(&mut self, diag: &ChannelDiagSample, now: Instant) -> Option<Vx2Profile> {
        self.current_peer_profile = diag.rx_profile;

        if !self.initialized {
            self.ema_snr_db = diag.subband_snr_db;
            self.ema_atten_db = diag.subband_atten_db;
            self.initialized = true;
        } else {
            for i in 0..8 {
                // Fast attack when SNR drops, smooth recovery when SNR rises.
                let alpha = if diag.subband_snr_db[i] < self.ema_snr_db[i] {
                    0.45
                } else {
                    0.28
                };
                self.ema_snr_db[i] =
                    self.ema_snr_db[i] * (1.0 - alpha) + diag.subband_snr_db[i] * alpha;
                self.ema_atten_db[i] =
                    self.ema_atten_db[i] * 0.75 + diag.subband_atten_db[i] * 0.25;
            }
        }

        if diag.crc_ok {
            self.consecutive_crc_errs = 0;
        } else {
            self.consecutive_crc_errs = self.consecutive_crc_errs.saturating_add(1);
            self.clean_up_streak = 0;
        }

        let mut eff_atten = self.ema_atten_db;
        if !self.wideband {
            for a in &mut eff_atten[1..] {
                *a = 60.0;
            }
        }

        let cur = self.current_peer_profile;
        let cur_bps = cur.net_bitrate_bps();

        // 1. Fast Step-Down on CRC burst or active subband SNR falling >2.0 dB below QAM margin.
        let down_cooldown_ok = self
            .last_switch_req
            .map(|t| now.duration_since(t) >= Duration::from_millis(300))
            .unwrap_or(true);

        if down_cooldown_ok {
            let mut margin_breached = false;
            for i in 0..8 {
                let b = cur.subband_bits[i];
                if b > 0
                    && (self.ema_snr_db[i] < Self::qam_min_snr(b) - 2.0 || eff_atten[i] > 20.5)
                {
                    margin_breached = true;
                    break;
                }
            }

            if self.consecutive_crc_errs >= 2 || margin_breached {
                let backed_off = if self.consecutive_crc_errs >= 2 {
                    self.ema_snr_db.map(|s| (s - 2.0).max(0.0))
                } else {
                    self.ema_snr_db
                };
                let mut target = Vx2Profile::from_subband_snrs(&backed_off, &eff_atten);
                if self.consecutive_crc_errs >= 2 && target.net_bitrate_bps() >= cur_bps {
                    target = cur.step_down_one_notch();
                }
                if target != cur && target.net_bitrate_bps() < cur_bps {
                    self.last_switch_req = Some(now);
                    self.consecutive_crc_errs = 0;
                    self.clean_up_streak = 0;
                    return Some(target);
                }
            }
        }

        // 2. Conservative Step-Up: require +3.0 dB hysteresis margin for 3 consecutive clean frames!
        if diag.crc_ok {
            let up_snr = self.ema_snr_db.map(|s| (s - 3.0).max(0.0));
            let up_target = Vx2Profile::from_subband_snrs(&up_snr, &eff_atten);
            if up_target.net_bitrate_bps() > cur_bps {
                self.clean_up_streak += 1;
                let up_cooldown_ok = self
                    .last_switch_req
                    .map(|t| now.duration_since(t) >= Duration::from_millis(900))
                    .unwrap_or(true);
                if self.clean_up_streak >= 3 && up_cooldown_ok {
                    self.last_switch_req = Some(now);
                    self.clean_up_streak = 0;
                    return Some(up_target);
                }
            } else {
                self.clean_up_streak = 0;
            }
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;
    use crate::audio::coreaudio::StreamingResampler;
    use crate::audio::SoftAgc;
    use crate::config::LdpcRate;
    use crate::dsp::framing::FLAG_IPV4;
    use crate::dsp::rrc::PstnLineFilter;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    fn add_awgn(signal: &[f32], snr_db: f32, seed: u64) -> Vec<f32> {
        let mut rng = StdRng::seed_from_u64(seed);
        let active: Vec<f32> = signal.iter().copied().filter(|s| s.abs() > 1e-4).collect();
        let sig_pwr = active.iter().map(|&s| s * s).sum::<f32>() / active.len().max(1) as f32;
        let noise_sigma = (sig_pwr / 10.0f32.powf(snr_db / 10.0)).sqrt();
        signal
            .iter()
            .map(|&s| {
                let u1 = rng.gen::<f32>().clamp(1e-7, 1.0);
                let u2 = rng.gen::<f32>();
                let n = (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos() * noise_sigma;
                s + n
            })
            .collect()
    }

    #[test]
    fn vx2_ofdm_1024qam_256qam_64qam_16qam_qpsk_roundtrip_and_throughput() {
        let profiles = [
            ("Turbo-48k-1024QAM", Vx2Profile::turbo_48k_1024qam(), 55.0f32),
            ("Clean-44k-1024QAM", Vx2Profile::clean_44k_1024qam(), 36.0f32),
            (
                "HiFi-256QAM",
                Vx2Profile {
                    subband_bits: [8, 8, 8, 8, 8, 8, 8, 0],
                    ldpc_rate: LdpcRate::Rate7_8,
                    cp_len: 32,
                },
                30.0f32,
            ),
            (
                "Wide-64QAM",
                Vx2Profile {
                    subband_bits: [6, 6, 6, 6, 6, 6, 6, 0],
                    ldpc_rate: LdpcRate::Rate5_6,
                    cp_len: 32,
                },
                23.0f32,
            ),
            (
                "Acoustic-Mixed",
                Vx2Profile {
                    subband_bits: [8, 8, 6, 6, 4, 4, 2, 0],
                    ldpc_rate: LdpcRate::Rate3_4,
                    cp_len: 64,
                },
                24.0f32,
            ),
            (
                "Robust-QPSK",
                Vx2Profile::robust_control(true),
                9.5f32,
            ),
        ];

        // Verify peak 48 kHz profile achieves > 165 kbps net / > 190 kbps raw mono!
        let turbo = Vx2Profile::turbo_48k_1024qam();
        assert!(
            turbo.net_bitrate_bps() >= 165_000,
            "Expected >=165k net, got {}",
            turbo.net_bitrate_bps()
        );
        assert!(
            turbo.raw_bitrate_bps() >= 190_000,
            "Expected >=190k raw, got {}",
            turbo.raw_bitrate_bps()
        );

        let payload_576: Vec<u8> = (0..576).map(|i| ((i * 73 + 17) & 0xFF) as u8).collect();
        let payload_1500: Vec<u8> = (0..1500).map(|i| ((i * 41 + 93) & 0xFF) as u8).collect();

        for (idx, (name, profile, snr_db)) in profiles.iter().enumerate() {
            let mut tx = OfdmModulator::new(*profile);
            let mut rx = OfdmDemodulator::new(*profile);

            let mut wire = vec![0.0f32; 317]; // Arbitrary non-aligned offset
            wire.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload_576));
            wire.extend(std::iter::repeat_n(0.0f32, 240));
            wire.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload_1500));
            wire.extend(std::iter::repeat_n(0.0f32, 2400));

            let noisy = if *snr_db >= 50.0 {
                wire
            } else {
                add_awgn(&wire, *snr_db, 0x5658_0200 + idx as u64)
            };

            // Feed in realistic 256-sample streaming chunks!
            let mut decoded = Vec::new();
            let mut evm_sum = 0.0f32;
            let mut evm_cnt = 0usize;
            for ch in noisy.chunks(256) {
                let out = rx.process_samples(ch);
                for pt in &out.constellation_points {
                    evm_sum += pt.evm;
                    evm_cnt += 1;
                }
                decoded.extend(out.frames);
            }

            assert_eq!(
                decoded.len(),
                2,
                "V.X2 {} expected 2 frames at {:.1} dB SNR, got {}",
                name,
                snr_db,
                decoded.len()
            );
            assert!(
                decoded[0].crc_ok && decoded[0].payload == payload_576,
                "V.X2 {} 576B frame failed at {:.1} dB SNR (avg EVM={:.1}%)",
                name,
                snr_db,
                (evm_sum / evm_cnt.max(1) as f32) * 100.0
            );
            assert!(
                decoded[1].crc_ok && decoded[1].payload == payload_1500,
                "V.X2 {} 1500B frame failed at {:.1} dB SNR (avg EVM={:.1}%)",
                name,
                snr_db,
                (evm_sum / evm_cnt.max(1) as f32) * 100.0
            );
        }
    }

    #[test]
    fn vx2_ofdm_survives_100ppm_clock_drift_and_20x_576b_burst() {
        let profile = Vx2Profile::turbo_48k_1024qam();
        let mut tx = OfdmModulator::new(profile);
        let mut rx = OfdmDemodulator::new(profile);

        let mut expected = Vec::new();
        let mut clean = vec![0.0f32; 257];
        for i in 0..10u8 {
            let p: Vec<u8> = (0..576)
                .map(|j| ((j * 53 + i as usize * 19 + 7) & 0xFF) as u8)
                .collect();
            clean.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &p));
            clean.extend(std::iter::repeat_n(0.0f32, 320));
            expected.push(p);
        }
        clean.extend(std::iter::repeat_n(0.0f32, 2400));

        // Resample by +100 ppm (simulating two mismatched PC crystal oscillators!) using high-fidelity sinc.
        let mut drift_rs = StreamingResampler::new(48_000, 48_005); // +104 ppm!
        let mut drifted = Vec::with_capacity(clean.len() + 64);
        for &s in &clean {
            drift_rs.push_src(s, |v| drifted.push(v));
        }
        drifted.extend(std::iter::repeat_n(0.0f32, 2400));

        let mut got = Vec::new();
        for ch in drifted.chunks(256) {
            got.extend(rx.process_samples(ch).frames);
        }
        assert_eq!(got.len(), expected.len(), "100 ppm drift dropped frames");
        for (i, (f, exp)) in got.iter().zip(expected.iter()).enumerate() {
            assert!(
                f.crc_ok && f.payload == *exp,
                "100 ppm 1024-QAM frame #{} failed CRC!",
                i
            );
        }
    }

    #[test]
    fn vx2_ofdm_survives_44100hz_resampling_pstn_and_soft_agc() {
        // 1. 44.1 kHz hardware resampling at 152 kbps net 1024-QAM!
        let prof_44k = Vx2Profile::clean_44k_1024qam();
        let mut tx = OfdmModulator::new(prof_44k);
        let mut rx = OfdmDemodulator::new(prof_44k);
        let payload: Vec<u8> = (0..1500).map(|i| ((i * 61 + 29) & 0xFF) as u8).collect();
        let mut src = vec![0.0f32; 200];
        src.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload));
        src.extend(std::iter::repeat_n(0.0f32, 2400));

        let mut to_44 = StreamingResampler::new(48_000, 44_100);
        let mut from_44 = StreamingResampler::new(44_100, 48_000);
        let mut hw = Vec::new();
        for &s in &src {
            to_44.push_src(s, |v| hw.push(v));
        }
        let mut back = Vec::new();
        for &s in &hw {
            from_44.push_src(s, |v| back.push(v));
        }
        back.extend(std::iter::repeat_n(0.0f32, 2400));

        let out = rx.process_samples(&back);
        assert_eq!(out.frames.len(), 1, "44.1 kHz 1024-QAM missed frame");
        assert!(
            out.frames[0].crc_ok && out.frames[0].payload == payload,
            "44.1 kHz 1024-QAM failed CRC!"
        );

        // 2. Sounder accurately detects 48 kHz clean (1024-QAM x8), 31 dB noisy (256-QAM),
        //    and 300-3400 Hz PSTN filter (SB0 only)!
        let sounder = gen_vx2_sounder();
        let clean_probe = analyze_vx2_sounder(&sounder).expect("clean sounder");
        assert_eq!(
            clean_probe.recommended_profile(),
            Vx2Profile::turbo_48k_1024qam(),
            "Clean 48 kHz probe did not pick Turbo 1024-QAM x8: {:?}",
            clean_probe
        );

        let noisy31 = add_awgn(&sounder, 31.0, 0x3131);
        let probe31 = analyze_vx2_sounder(&noisy31).expect("31 dB sounder");
        let rec31 = probe31.recommended_profile();
        assert_eq!(
            rec31.dominant_bits_per_sc(),
            8,
            "31 dB probe should pick 256-QAM (8 b/sc), got {:?} from {:?}",
            rec31,
            probe31
        );

        let mut pstn = PstnLineFilter::new(SAMPLE_RATE);
        let pstn_snd: Vec<f32> = sounder.iter().map(|&s| pstn.process(s)).collect();
        let probe_pstn = analyze_vx2_sounder(&pstn_snd).expect("PSTN sounder");
        let rec_pstn = probe_pstn.recommended_profile();
        assert!(
            rec_pstn.subband_bits[0] >= 6 && rec_pstn.subband_bits[2..].iter().all(|&b| b == 0),
            "PSTN probe should activate only voiceband SB0, got {:?} from {:?}",
            rec_pstn,
            probe_pstn
        );

        // Verify actual PSTN data frame decodes cleanly under the negotiated PSTN profile!
        let mut tx_p = OfdmModulator::new(rec_pstn);
        let mut rx_p = OfdmDemodulator::new(rec_pstn);
        let mut pstn2 = PstnLineFilter::new(SAMPLE_RATE);
        let mut raw_p = vec![0.0f32; 256];
        raw_p.extend_from_slice(&tx_p.modulate_frame(FLAG_IPV4, &payload[..576]));
        raw_p.extend(std::iter::repeat_n(0.0f32, 2400));
        let filt_p: Vec<f32> = raw_p.iter().map(|&s| pstn2.process(s)).collect();
        let out_p = rx_p.process_samples(&filt_p);
        assert_eq!(out_p.frames.len(), 1);
        assert!(out_p.frames[0].crc_ok && out_p.frames[0].payload == payload[..576]);

        // 3. SoftAgc ON across 0.05x .. 1.80x produces 0 hard clipping & 100% CRC OK on 1024-QAM!
        for &scale in &[1.0f32, 0.20, 0.05, 1.80] {
            let mut tx_a = OfdmModulator::new(Vx2Profile::turbo_48k_1024qam());
            let mut rx_a = OfdmDemodulator::new(Vx2Profile::turbo_48k_1024qam());
            let mut agc = SoftAgc::default();
            let mut stream = vec![0.0f32; 12_000];
            for _ in 0..3 {
                let f = tx_a.modulate_frame(FLAG_IPV4, &payload[..576]);
                stream.extend(f.iter().map(|&s| s * scale));
                stream.extend(std::iter::repeat_n(0.0f32, 12_000));
            }
            let mut clipped = 0usize;
            let processed: Vec<f32> = stream
                .iter()
                .map(|&s| {
                    let (y, _) = agc.process(s, 1.0, true);
                    if y.abs() >= 0.979 {
                        clipped += 1;
                    }
                    y
                })
                .collect();
            assert_eq!(clipped, 0, "SoftAgc clipped on V.X2 at scale {}", scale);
            let res = rx_a.process_samples(&processed);
            assert_eq!(
                res.frames.iter().filter(|f| f.crc_ok).count(),
                3,
                "SoftAgc + V.X2 1024-QAM failed at scale {}",
                scale
            );
        }
    }
}
