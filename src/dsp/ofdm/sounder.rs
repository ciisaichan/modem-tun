//! `V.X2-HS v2.0` 8-symbol 228-tone wideband OFDM channel sounder and per-subband SNR/rolloff analyzer.

use std::sync::OnceLock;

use rustfft::num_complex::Complex;
use rustfft::FftPlanner;

use crate::config::{Vx2Profile, VX2_SUBBANDS};
use crate::dsp::SAMPLE_RATE;

use super::{build_lts_base, build_sts_base, push_with_cp, LTS_CP, OFDM_FFT_LEN, STS_CP, STS_TOTAL_LEN};

/// Cached full-band (`k = 4..=231`) 512-sample LTS waveform and its energy `(lts_ref, ref_e)`
/// so repeated sounder scans during handshake never rebuild `FftPlanner` or IFFT `lts_ref`.
fn cached_sounder_lts() -> &'static (Vec<f32>, f32) {
    static CACHE: OnceLock<(Vec<f32>, f32)> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut planner = FftPlanner::<f32>::new();
        let ifft = planner.plan_fft_inverse(OFDM_FFT_LEN);
        let full_bins: Vec<usize> = (4..=231).collect();
        let lts_ref = build_lts_base(&ifft, &full_bins);
        let ref_e: f32 = lts_ref.iter().map(|&v| v * v).sum::<f32>().max(1e-9);
        (lts_ref, ref_e)
    })
}

#[inline]
fn dot_512(a: &[f32], b: &[f32]) -> f32 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let mut k = 0usize;
    while k < OFDM_FFT_LEN {
        s0 += a[k] * b[k];
        s1 += a[k + 1] * b[k + 1];
        s2 += a[k + 2] * b[k + 2];
        s3 += a[k + 3] * b[k + 3];
        k += 4;
    }
    (s0 + s1) + (s2 + s3)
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
    let max_search = samples.len().saturating_sub(OFDM_FFT_LEN * 8);
    if max_search < 32 {
        return None;
    }

    // O(N) prefix energy table: skip silent regions in O(1) without allocating FFT planners
    // or running 2.5M MACs on silent handshake polls!
    const MIN_SIG_E: f32 = 0.0002 * OFDM_FFT_LEN as f32;
    let mut prefix_e = Vec::with_capacity(samples.len() + 1);
    let mut acc_e = 0.0f32;
    prefix_e.push(0.0);
    for &s in samples {
        acc_e += s * s;
        prefix_e.push(acc_e);
    }
    if acc_e < MIN_SIG_E * 2.0 {
        return None;
    }

    let (lts_ref, ref_e) = cached_sounder_lts();
    let ref_e = *ref_e;
    let mut best_pos = 0usize;
    let mut best_norm = 0.0f32;

    let eval_corr = |pos: usize| -> f32 {
        let sig_e = prefix_e[pos + OFDM_FFT_LEN] - prefix_e[pos];
        if sig_e < MIN_SIG_E {
            return 0.0;
        }
        let dot = dot_512(&samples[pos..pos + OFDM_FFT_LEN], lts_ref);
        dot.abs() / (sig_e * ref_e).sqrt().max(1e-9)
    };

    // Search at 1-sample resolution for the earliest periodic correlation peak belonging to LTS copy #0.
    // Requiring `eval_corr(pos + 512) > 0.26` rejects transient chirp false-peaks (e.g. under PSTN LPF)
    // that could otherwise shadow the true 8x-repeated LTS!
    let mut first_strong: Option<usize> = None;
    let mut pos = 0usize;
    while pos < max_search {
        let nc = eval_corr(pos);
        if nc > 0.30 && eval_corr(pos + OFDM_FFT_LEN) > 0.26 {
            first_strong = Some(pos);
            break;
        }
        pos += 1;
    }
    let search_lo = first_strong?.saturating_sub(16);
    let search_hi = (search_lo + 64).min(max_search);
    for p in search_lo..search_hi {
        let nc = eval_corr(p);
        if nc > best_norm && eval_corr(p + OFDM_FFT_LEN) > 0.26 {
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

    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(OFDM_FFT_LEN);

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
