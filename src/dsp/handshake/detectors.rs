//! Parseval-normalized DFT / Goertzel tone detectors, V.34 21-tone comb SNR estimator,
//! and V.X1 31-tone Hann-windowed wideband comb line-quality analyzer.

use std::f64::consts::TAU as TAU64;

use crate::dsp::SAMPLE_RATE;

use super::{
    Vx1LineProbeResult, V34_ACTIVE_HARMONICS, V34_NOTCH_HARMONICS, VX1_ALL_ACTIVE_COUNT,
    VX1_LOW_ACTIVE, VX1_LOW_NOTCH, VX1_MID_ACTIVE, VX1_MID_NOTCH, VX1_ULTRA_ACTIVE,
    VX1_ULTRA_NOTCH, VX1_UPPER_ACTIVE, VX1_UPPER_NOTCH,
};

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
pub(super) struct Vx1RawBlockStats {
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

pub(super) fn measure_vx1_comb_raw(samples: &[f32]) -> Option<Vx1RawBlockStats> {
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

pub(super) fn finalize_vx1_probe(blocks: &[Vx1RawBlockStats]) -> Vx1LineProbeResult {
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
