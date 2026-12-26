//! Partitioned Block Frequency-Domain Adaptive Filter (PBFDAF / MDF) with Foreground/Background
//! Shadow Filter double-talk protection and integrated FFT bulk-delay auto-calibration.

use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::dsp::SAMPLE_RATE;

use super::{
    estimate_bulk_delay, AecConfig, AecMetrics, AEC_BLOCK_SIZE, AEC_FFT_SIZE, CAL_CAPTURE_SAMPLES,
    DELAY_LINE_CAP, DELAY_LINE_MASK,
};

/// Number of unique Hermitian frequency bins (`0..=N/2 = 129`) for real 256-pt FFTs.
const AEC_HALF_SPEC: usize = AEC_FFT_SIZE / 2 + 1;

/// Partitioned Block Frequency-Domain Adaptive Filter (PBFDAF / MDF) with Foreground/Background
/// Shadow Filter double-talk protection and integrated FFT bulk-delay auto-calibration.
pub struct AcousticEchoCanceller {
    config: AecConfig,
    fft_fwd: Arc<dyn Fft<f32>>,
    fft_inv: Arc<dyn Fft<f32>>,
    fft_scratch: Vec<Complex<f32>>,

    // Circular TX reference bulk-delay ring buffer.
    delay_line: Vec<f32>,
    delay_write: usize,
    bulk_delay: usize,

    // Sample-by-sample streaming block accumulator (`B = 128`).
    tx_block: [f32; AEC_BLOCK_SIZE],
    rx_block: [f32; AEC_BLOCK_SIZE],
    out_block: [f32; AEC_BLOCK_SIZE],
    block_pos: usize,

    // Overlap-save previous delayed-TX half-block.
    x_prev: [f32; AEC_BLOCK_SIZE],
    /// Remaining active blocks before `x_prev` and all `x_hist` partitions are identically zero.
    tx_active_blocks: usize,
    // Ring of P Hermitian half-spectra `X_0 .. X_{P-1}` (`0..=128`).
    x_hist: Vec<Vec<Complex<f32>>>,
    x_hist_head: usize,

    // Foreground (active demodulator path) and Background (adapting shadow) half-spectra (`0..=128`).
    w_fg: Vec<Vec<Complex<f32>>>,
    w_bg: Vec<Vec<Complex<f32>>>,
    // Smoothed per-bin total partition power `S[k]` (`0..=128`).
    power_smooth: Vec<f32>,

    // Scratch complex buffers reused per block (zero allocations in audio callback!).
    buf_x: Vec<Complex<f32>>,
    buf_y_fg: Vec<Complex<f32>>,
    buf_y_bg: Vec<Complex<f32>>,
    buf_e_bg: Vec<Complex<f32>>,
    buf_grad: Vec<Complex<f32>>,

    // Calibration & training state.
    calibrating: bool,
    cal_tx: Vec<f32>,
    cal_rx: Vec<f32>,
    training_mode: bool,
    calibrated: bool,

    // Shadow-filter smoothed energy trackers & telemetry.
    ema_d: f32,
    ema_fg: f32,
    ema_bg: f32,
    bg_better_streak: u32,
    bg_worse_streak: u32,
    echo_leak_streak: u32,
    reconverge_blocks: u32,
    single_talk_streak: u32,
    erle_db: f32,
    shadow_copies: u64,
    shadow_resets: u64,
}

impl AcousticEchoCanceller {
    pub fn new(config: AecConfig) -> Self {
        let partitions = config.partitions.clamp(4, 32);
        let mut cfg = config;
        cfg.partitions = partitions;
        cfg.max_bulk_delay_samples = cfg.max_bulk_delay_samples.min(DELAY_LINE_CAP - AEC_BLOCK_SIZE - 1);

        let mut planner = FftPlanner::<f32>::new();
        let fft_fwd = planner.plan_fft_forward(AEC_FFT_SIZE);
        let fft_inv = planner.plan_fft_inverse(AEC_FFT_SIZE);
        let scratch_len = fft_fwd
            .get_inplace_scratch_len()
            .max(fft_inv.get_inplace_scratch_len());

        let zero_spec = vec![Complex::new(0.0, 0.0); AEC_FFT_SIZE];
        let zero_half = vec![Complex::new(0.0, 0.0); AEC_HALF_SPEC];
        Self {
            config: cfg,
            fft_fwd,
            fft_inv,
            fft_scratch: vec![Complex::new(0.0, 0.0); scratch_len],
            delay_line: vec![0.0; DELAY_LINE_CAP],
            delay_write: 0,
            bulk_delay: 0,
            tx_block: [0.0; AEC_BLOCK_SIZE],
            rx_block: [0.0; AEC_BLOCK_SIZE],
            out_block: [0.0; AEC_BLOCK_SIZE],
            block_pos: 0,
            x_prev: [0.0; AEC_BLOCK_SIZE],
            tx_active_blocks: 0,
            x_hist: vec![zero_half.clone(); partitions],
            x_hist_head: 0,
            w_fg: vec![zero_half.clone(); partitions],
            w_bg: vec![zero_half; partitions],
            power_smooth: vec![1e-4; AEC_HALF_SPEC],
            buf_x: zero_spec.clone(),
            buf_y_fg: zero_spec.clone(),
            buf_y_bg: zero_spec.clone(),
            buf_e_bg: zero_spec.clone(),
            buf_grad: zero_spec,
            calibrating: false,
            cal_tx: Vec::with_capacity(CAL_CAPTURE_SAMPLES + AEC_BLOCK_SIZE),
            cal_rx: Vec::with_capacity(CAL_CAPTURE_SAMPLES + AEC_BLOCK_SIZE),
            training_mode: false,
            calibrated: false,
            ema_d: 0.0,
            ema_fg: 0.0,
            ema_bg: 0.0,
            bg_better_streak: 0,
            bg_worse_streak: 0,
            echo_leak_streak: 0,
            reconverge_blocks: 0,
            single_talk_streak: 0,
            erle_db: 0.0,
            shadow_copies: 0,
            shadow_resets: 0,
        }
    }

    /// Reset adaptive filter weights while preserving the current `bulk_delay` setting.
    pub fn reset_filters(&mut self) {
        self.x_prev = [0.0; AEC_BLOCK_SIZE];
        self.tx_active_blocks = 0;
        self.x_hist_head = 0;
        for p in 0..self.config.partitions {
            self.x_hist[p].fill(Complex::new(0.0, 0.0));
            self.w_fg[p].fill(Complex::new(0.0, 0.0));
            self.w_bg[p].fill(Complex::new(0.0, 0.0));
        }
        self.power_smooth.fill(1e-4);
        self.ema_d = 0.0;
        self.ema_fg = 0.0;
        self.ema_bg = 0.0;
        self.bg_better_streak = 0;
        self.bg_worse_streak = 0;
        self.echo_leak_streak = 0;
        self.reconverge_blocks = 0;
        self.single_talk_streak = 0;
    }

    /// Begin automatic `EC-TRN` bulk-delay calibration + fast silent-peer training.
    ///
    /// Captures the first `240 ms` of active TX PRBS + RX mic audio, runs `estimate_bulk_delay`,
    /// replays the captured buffer immediately through PBFDAF, and stays in fast training mode
    /// until [`finish_training`](Self::finish_training) is called.
    pub fn begin_calibration(&mut self) {
        self.reset_filters();
        self.cal_tx.clear();
        self.cal_rx.clear();
        self.calibrating = true;
        self.training_mode = true;
        self.calibrated = false;
        self.erle_db = 0.0;
    }

    /// Exit silent `EC-TRN` training mode and switch to shadow-protected full-duplex online mode.
    pub fn finish_training(&mut self) {
        if self.calibrating && self.cal_tx.len() >= 2048 {
            self.complete_calibration_replay();
        }
        self.calibrating = false;
        self.training_mode = false;
        // Ensure foreground holds the best trained weights cleanly before data starts.
        if self.ema_bg > 0.0 && self.ema_bg < self.ema_fg {
            self.copy_bg_to_fg();
        }
        self.bg_better_streak = 0;
        self.bg_worse_streak = 0;
        self.echo_leak_streak = 0;
        self.reconverge_blocks = 0;
        self.single_talk_streak = 0;
        self.shadow_copies = 0;
        self.shadow_resets = 0;
    }

    /// Explicitly configure the bulk delay (in samples) and clear adaptive weights.
    #[allow(dead_code)]
    pub fn set_bulk_delay(&mut self, samples: usize) {
        self.bulk_delay = samples.min(self.config.max_bulk_delay_samples);
        self.reset_filters();
    }

    /// Toggle fast single-talk training mode manually (e.g. unit tests with known bulk delay).
    #[allow(dead_code)]
    pub fn set_training_mode(&mut self, enabled: bool) {
        self.training_mode = enabled;
        if !enabled {
            self.calibrating = false;
        }
    }

    pub fn metrics(&self) -> AecMetrics {
        AecMetrics {
            bulk_delay_samples: self.bulk_delay,
            bulk_delay_ms: self.bulk_delay as f32 * 1000.0 / SAMPLE_RATE as f32,
            erle_db: self.erle_db,
            calibrated: self.calibrated,
            training_active: self.training_mode || self.calibrating,
            shadow_copies: self.shadow_copies,
            shadow_resets: self.shadow_resets,
        }
    }

    /// Export a downsampled magnitude envelope (`bins` entries in `[0.0, 1.0]`) of the active
    /// Foreground echo impulse response across `0 .. P*B` taps (`0..53.3 ms` after `D_bulk`).
    pub fn export_ir_preview(&mut self, bins: usize) -> Vec<f32> {
        let bins = bins.max(8);
        let total_taps = self.config.partitions * AEC_BLOCK_SIZE;
        let mut ir_mag = vec![0.0f32; total_taps];
        let inv_n = 1.0 / AEC_FFT_SIZE as f32;

        for p in 0..self.config.partitions {
            self.buf_grad[..AEC_HALF_SPEC].copy_from_slice(&self.w_fg[p]);
            for k in 1..(AEC_FFT_SIZE / 2) {
                self.buf_grad[AEC_FFT_SIZE - k] = self.buf_grad[k].conj();
            }
            self.fft_inv
                .process_with_scratch(&mut self.buf_grad, &mut self.fft_scratch);
            let base = p * AEC_BLOCK_SIZE;
            for j in 0..AEC_BLOCK_SIZE {
                ir_mag[base + j] = (self.buf_grad[j].re * inv_n).abs();
            }
        }

        let peak = ir_mag.iter().copied().fold(1e-6f32, f32::max);
        let mut out = Vec::with_capacity(bins);
        for b in 0..bins {
            let s0 = (b * total_taps) / bins;
            let s1 = (((b + 1) * total_taps) / bins).max(s0 + 1).min(total_taps);
            let m = ir_mag[s0..s1].iter().copied().fold(0.0f32, f32::max);
            out.push((m / peak).clamp(0.0, 1.0));
        }
        out
    }

    /// Process one 48 kHz sample pair `(tx_ref, rx_mic)` strictly BEFORE SoftAGC, returning
    /// the echo-cancelled residual sample `e_fg` (constant `128`-sample / `2.67 ms` buffering).
    #[inline]
    pub fn process_sample(&mut self, tx_ref: f32, rx_mic: f32) -> f32 {
        // 1. Write raw linear TX reference into the bulk-delay ring and read delayed sample.
        self.delay_line[self.delay_write] = tx_ref;
        let read_idx = self.delay_write.wrapping_sub(self.bulk_delay) & DELAY_LINE_MASK;
        let tx_delayed = self.delay_line[read_idx];
        self.delay_write = (self.delay_write + 1) & DELAY_LINE_MASK;

        // 2. Stream into `B = 128` hop block and emit previous cancelled block sample.
        let out = self.out_block[self.block_pos];
        self.tx_block[self.block_pos] = tx_delayed;
        self.rx_block[self.block_pos] = rx_mic;
        self.block_pos += 1;

        if self.block_pos >= AEC_BLOCK_SIZE {
            self.block_pos = 0;
            // If auto-calibrating during `EC-TRN`, capture block-aligned raw `(tx_ref, rx_mic)`!
            if self.calibrating {
                let mut raw_tx_blk = [0.0f32; AEC_BLOCK_SIZE];
                let mut blk_pow = 0.0f32;
                for i in 0..AEC_BLOCK_SIZE {
                    let back = AEC_BLOCK_SIZE - i;
                    let idx = self.delay_write.wrapping_sub(back) & DELAY_LINE_MASK;
                    let s = self.delay_line[idx];
                    raw_tx_blk[i] = s;
                    blk_pow += s * s;
                }
                if !self.cal_tx.is_empty() || blk_pow > 1e-3 {
                    self.cal_tx.extend_from_slice(&raw_tx_blk);
                    self.cal_rx.extend_from_slice(&self.rx_block);
                    if self.cal_tx.len() >= CAL_CAPTURE_SAMPLES {
                        self.complete_calibration_replay();
                    }
                }
            }

            let tx_blk = self.tx_block;
            let rx_blk = self.rx_block;
            let mut out_blk = [0.0f32; AEC_BLOCK_SIZE];
            self.process_block(&tx_blk, &rx_blk, &mut out_blk);
            self.out_block = out_blk;
        }

        out
    }

    /// Process a contiguous slice of `(tx_ref, rx_mic)` pairs (convenience wrapper for tests/batch).
    #[allow(dead_code)]
    pub fn process_slice(&mut self, tx_ref: &[f32], rx_mic: &[f32]) -> Vec<f32> {
        let n = tx_ref.len().min(rx_mic.len());
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            out.push(self.process_sample(tx_ref[i], rx_mic[i]));
        }
        out
    }

    fn complete_calibration_replay(&mut self) {
        let (est_delay, score) =
            estimate_bulk_delay(&self.cal_tx, &self.cal_rx, self.config.max_bulk_delay_samples);
        self.calibrating = false;

        if score < 0.06 {
            // No significant acoustic echo detected (e.g., muted mic or completely isolated link).
            self.bulk_delay = 0;
            self.reset_filters();
            self.calibrated = false;
            return;
        }

        self.bulk_delay = est_delay.min(self.config.max_bulk_delay_samples);
        self.reset_filters();
        self.calibrated = true;

        // Seed `tx_block`, `x_prev`, and `x_hist` directly from the circular `delay_line`
        // using the newly locked `bulk_delay` — O(P) tiny FFTs (<0.2 ms), ZERO real-time audio stall!
        for i in 0..AEC_BLOCK_SIZE {
            let back = AEC_BLOCK_SIZE - i;
            let idx = self
                .delay_write
                .wrapping_sub(back + self.bulk_delay)
                & DELAY_LINE_MASK;
            self.tx_block[i] = self.delay_line[idx];
        }
        for p in 0..self.config.partitions {
            for i in 0..AEC_FFT_SIZE {
                let back = (p + 3) * AEC_BLOCK_SIZE - i;
                let idx = self
                    .delay_write
                    .wrapping_sub(back + self.bulk_delay)
                    & DELAY_LINE_MASK;
                self.buf_x[i] = Complex::new(self.delay_line[idx], 0.0);
            }
            self.fft_fwd
                .process_with_scratch(&mut self.buf_x, &mut self.fft_scratch);
            let hist_slot = (self.x_hist_head + p) % self.config.partitions;
            self.x_hist[hist_slot].copy_from_slice(&self.buf_x[..AEC_HALF_SPEC]);
        }
        self.tx_active_blocks = self.config.partitions + 2;
        for i in 0..AEC_BLOCK_SIZE {
            let back = 2 * AEC_BLOCK_SIZE - i;
            let idx = self
                .delay_write
                .wrapping_sub(back + self.bulk_delay)
                & DELAY_LINE_MASK;
            self.x_prev[i] = self.delay_line[idx];
        }
    }

    fn copy_bg_to_fg(&mut self) {
        for p in 0..self.config.partitions {
            self.w_fg[p].copy_from_slice(&self.w_bg[p]);
        }
        self.shadow_copies += 1;
    }

    fn reset_bg_to_fg(&mut self) {
        for p in 0..self.config.partitions {
            self.w_bg[p].copy_from_slice(&self.w_fg[p]);
        }
        self.shadow_resets += 1;
    }

    fn process_block(
        &mut self,
        tx_blk: &[f32; AEC_BLOCK_SIZE],
        rx_blk: &[f32; AEC_BLOCK_SIZE],
        out_blk: &mut [f32; AEC_BLOCK_SIZE],
    ) {
        let p_count = self.config.partitions;
        let half = AEC_FFT_SIZE / 2;
        let inv_n = 1.0 / AEC_FFT_SIZE as f32;

        // Fast TX-silence bypass: when local TX has been silent across the full `x_prev + P`
        // partition window, exact linear echo is identically 0 -> zero FFTs, zero MACs!
        let mut p_x = 0.0f32;
        for &x in tx_blk {
            p_x += x * x;
        }
        if p_x > 1e-18 {
            self.tx_active_blocks = p_count + 1;
        } else if self.tx_active_blocks == 0 && !self.calibrating {
            out_blk.copy_from_slice(rx_blk);
            return;
        } else {
            self.tx_active_blocks = self.tx_active_blocks.saturating_sub(1);
        }

        // 1. Build 50% overlap-save frame `[x_prev | tx_blk]` -> FFT -> store half-spectrum `0..=128`.
        let prev_silent = p_x <= 1e-18 && self.x_prev.iter().all(|&v| v.abs() <= 1e-9);
        self.x_hist_head = if self.x_hist_head == 0 {
            p_count - 1
        } else {
            self.x_hist_head - 1
        };
        if prev_silent {
            self.x_prev = [0.0; AEC_BLOCK_SIZE];
            self.x_hist[self.x_hist_head].fill(Complex::new(0.0, 0.0));
        } else {
            for i in 0..AEC_BLOCK_SIZE {
                self.buf_x[i] = Complex::new(self.x_prev[i], 0.0);
                self.buf_x[AEC_BLOCK_SIZE + i] = Complex::new(tx_blk[i], 0.0);
            }
            self.x_prev.copy_from_slice(tx_blk);

            self.fft_fwd
                .process_with_scratch(&mut self.buf_x, &mut self.fft_scratch);
            self.x_hist[self.x_hist_head].copy_from_slice(&self.buf_x[..AEC_HALF_SPEC]);
        }

        // 2. Partitioned frequency-domain convolution over Hermitian half-spectrum `0..=128`
        //    (halves MAC count for real signals; conjugate-mirror `129..256` once before IFFT).
        for k in 0..AEC_HALF_SPEC {
            self.buf_y_fg[k] = Complex::new(0.0, 0.0);
            self.buf_y_bg[k] = Complex::new(0.0, 0.0);
        }

        for p in 0..p_count {
            let x_idx = (self.x_hist_head + p) % p_count;
            let x_spec = &self.x_hist[x_idx];
            let wf = &self.w_fg[p];
            let wb = &self.w_bg[p];
            for k in 0..AEC_HALF_SPEC {
                let xk = x_spec[k];
                self.buf_y_fg[k] += wf[k] * xk;
                self.buf_y_bg[k] += wb[k] * xk;
            }
        }
        for k in 1..half {
            self.buf_y_fg[AEC_FFT_SIZE - k] = self.buf_y_fg[k].conj();
            self.buf_y_bg[AEC_FFT_SIZE - k] = self.buf_y_bg[k].conj();
        }

        self.fft_inv
            .process_with_scratch(&mut self.buf_y_fg, &mut self.fft_scratch);
        self.fft_inv
            .process_with_scratch(&mut self.buf_y_bg, &mut self.fft_scratch);

        // 3. Extract valid upper half `[128..256]` (exact linear convolution!) and form errors.
        let mut p_d = 0.0f32;
        let mut p_fg = 0.0f32;
        let mut p_bg = 0.0f32;
        let mut p_y_fg = 0.0f32;
        let mut cross_ef_yf = 0.0f32;

        for i in 0..AEC_BLOCK_SIZE {
            let d = rx_blk[i];
            let yf = self.buf_y_fg[AEC_BLOCK_SIZE + i].re * inv_n;
            let yb = self.buf_y_bg[AEC_BLOCK_SIZE + i].re * inv_n;
            let ef = d - yf;
            let eb = d - yb;

            out_blk[i] = ef;
            self.buf_e_bg[i] = Complex::new(0.0, 0.0);
            self.buf_e_bg[AEC_BLOCK_SIZE + i] = Complex::new(eb, 0.0);

            p_d += d * d;
            p_fg += ef * ef;
            p_bg += eb * eb;
            p_y_fg += yf * yf;
            cross_ef_yf += ef * yf;
        }

        // If calibrating (collecting initial PRBS before D_bulk lock), skip adaptation until replay.
        if self.calibrating {
            return;
        }

        // 4. Update per-bin smoothed total partition power `S[k]` on half-spectrum `0..=128`.
        let mut mean_bin_pow = 0.0f32;
        for k in 0..AEC_HALF_SPEC {
            let mut sum_p = 0.0f32;
            for p in 0..p_count {
                sum_p += self.x_hist[p][k].norm_sqr();
            }
            // Fast upward attack, slower decay keeps normalization rock-steady during bursts.
            let alpha = if sum_p > self.power_smooth[k] {
                0.35
            } else {
                0.08
            };
            self.power_smooth[k] = (1.0 - alpha) * self.power_smooth[k] + alpha * sum_p;
            let mult = if k == 0 || k == half { 1.0 } else { 2.0 };
            mean_bin_pow += self.power_smooth[k] * mult;
        }
        mean_bin_pow /= AEC_FFT_SIZE as f32;

        // Only adapt when local TX reference has meaningful energy!
        const TX_ACTIVE_POW_THRESH: f32 = 1e-4;
        if p_x < TX_ACTIVE_POW_THRESH {
            return;
        }

        // 5. Choose step size `mu` for Background filter (aggressive in training, DTD-guarded online).
        // Normalized cross-correlation |corr(e_fg, y_fg)| cleanly distinguishes genuine echo leakage
        // (high correlation with predicted echo) from uncorrelated far-end double-talk (near zero!).
        let corr_ef_yf = if p_fg > 1e-8 && p_y_fg > 1e-8 {
            cross_ef_yf.abs() / (p_fg * p_y_fg).sqrt()
        } else {
            0.0
        };
        let far_ratio = p_fg / (p_y_fg + 1e-5);
        let is_single_talk = far_ratio < 0.04 && p_y_fg > 1e-4;
        if !self.training_mode {
            // Compare `p_y_fg` against `p_x` (NOT `p_d`!) so loud far-end double-talk never
            // mimics a missing echo estimate; require sustained correlation across >= 22 blocks (~59 ms).
            let leak_now =
                p_x > 0.005 && (corr_ef_yf > 0.32 || (p_y_fg < 0.03 * p_x && p_d > 0.005));
            if leak_now {
                self.echo_leak_streak = self.echo_leak_streak.saturating_add(1).min(48);
            } else {
                self.echo_leak_streak = self.echo_leak_streak.saturating_sub(2);
            }
        }
        // Require >= 22 consecutive blocks (~59 ms) of sustained correlated echo leakage before
        // treating the echo path as changed — completely immune to identical TX/RX modem preambles!
        // Once a genuine shadow promotion occurs, keep a brief reconvergence window open so all
        // remaining reverberation partitions settle cleanly past 40 dB ERLE.
        let reconverging = self.reconverge_blocks > 0;
        if reconverging {
            self.reconverge_blocks -= 1;
        }
        let echo_path_changed = !self.calibrated || self.echo_leak_streak >= 22 || reconverging;

        let mu = if self.training_mode {
            self.config.mu_training
        } else if echo_path_changed {
            self.config.mu_single_talk * 0.85
        } else if is_single_talk {
            self.config.mu_single_talk * 0.35
        } else {
            // Active double-talk while foreground echo canceller is healthy: keep BG frozen (0.0)
            // so uncorrelated far-end QAM/OFDM frames can never be overfit!
            self.config.mu_double_talk * 0.0
        };

        // 6. Compute constrained PBFDAF-MDF gradient update on Background filter `w_bg` when `mu > 0`.
        if mu > 0.0 {
            self.fft_fwd
                .process_with_scratch(&mut self.buf_e_bg, &mut self.fft_scratch);

            // Dynamic spectral regularization prevents noisy low-energy edge bins from exploding.
            let reg = (mean_bin_pow * 1e-3).max(1e-4);
            let leak = if self.training_mode { 1.0 } else { 0.99999 };

            for p in 0..p_count {
                let x_idx = (self.x_hist_head + p) % p_count;
                let x_spec = &self.x_hist[x_idx];
                for k in 0..AEC_HALF_SPEC {
                    let scale = mu / (self.power_smooth[k] + reg);
                    self.buf_grad[k] = x_spec[k].conj() * self.buf_e_bg[k] * scale;
                }
                for k in 1..half {
                    self.buf_grad[AEC_FFT_SIZE - k] = self.buf_grad[k].conj();
                }
                // Exact time-domain gradient constraint: zero upper 128 taps so circular aliasing is 0!
                self.fft_inv
                    .process_with_scratch(&mut self.buf_grad, &mut self.fft_scratch);
                for j in 0..AEC_BLOCK_SIZE {
                    self.buf_grad[j] = Complex::new(self.buf_grad[j].re * inv_n, 0.0);
                }
                for j in AEC_BLOCK_SIZE..AEC_FFT_SIZE {
                    self.buf_grad[j] = Complex::new(0.0, 0.0);
                }
                self.fft_fwd
                    .process_with_scratch(&mut self.buf_grad, &mut self.fft_scratch);

                let wb = &mut self.w_bg[p];
                for k in 0..AEC_HALF_SPEC {
                    wb[k] = wb[k] * leak + self.buf_grad[k];
                }
            }
        }

        // 7. Update rolling energy EMAs & Foreground/Background Shadow Transfer / Reset guard.
        let ema_a = if self.training_mode { 0.25 } else { 0.12 };
        if self.ema_d == 0.0 {
            self.ema_d = p_d;
            self.ema_fg = p_fg;
            self.ema_bg = p_bg;
        } else {
            self.ema_d = (1.0 - ema_a) * self.ema_d + ema_a * p_d;
            self.ema_fg = (1.0 - ema_a) * self.ema_fg + ema_a * p_fg;
            self.ema_bg = (1.0 - ema_a) * self.ema_bg + ema_a * p_bg;
        }

        if self.training_mode {
            // Far-end is guaranteed silent during `EC-TRN`: promote immediately whenever BG improves!
            if p_bg <= p_fg * 1.05 || self.ema_bg < self.ema_fg {
                self.copy_bg_to_fg();
            }
            if self.ema_d > 1e-6 && self.ema_fg > 1e-11 {
                let erle = 10.0 * (self.ema_d / self.ema_fg).log10();
                self.erle_db = erle.clamp(0.0, 65.0);
            }
        } else {
            // Online Full-Duplex Shadow Filter Guard:
            // Promote BG -> FG only when adaptation is actively permitted and BG beats FG decisively!
            let promo_thresh = if is_single_talk { 0.80 } else { 0.58 };
            let need_streak = if is_single_talk { 6 } else { 10 };
            if mu > 0.0 && self.ema_bg < promo_thresh * self.ema_fg && self.ema_bg < 0.85 * self.ema_d {
                self.bg_better_streak += 1;
                self.bg_worse_streak = 0;
                if self.bg_better_streak >= need_streak {
                    self.copy_bg_to_fg();
                    self.ema_fg = self.ema_bg;
                    self.bg_better_streak = 0;
                    if !is_single_talk {
                        self.reconverge_blocks = 180;
                    }
                }
            } else if self.ema_bg > 1.25 * self.ema_fg {
                // Double-talk pushed BG off track -> snap BG right back to safe FG!
                self.bg_worse_streak += 1;
                self.bg_better_streak = 0;
                if self.bg_worse_streak >= 3 {
                    self.reset_bg_to_fg();
                    self.ema_bg = self.ema_fg;
                    self.bg_worse_streak = 0;
                }
            } else {
                self.bg_better_streak = 0;
                self.bg_worse_streak = 0;
            }

            // Update single-talk ERLE readout only during sustained pure single-talk pauses
            // (>= 10 consecutive blocks = 27 ms with < -18 dB residual), never deflated by far-end edges!
            let pure_single_talk = far_ratio < 0.015 && p_y_fg > 5e-4 && p_d > 5e-4;
            if pure_single_talk {
                self.single_talk_streak = self.single_talk_streak.saturating_add(1);
                if self.single_talk_streak >= 10 {
                    let inst_erle = (10.0 * (p_d / p_fg.max(1e-11)).log10()).clamp(0.0, 65.0);
                    self.erle_db = if self.erle_db < 1.0 {
                        inst_erle
                    } else {
                        self.erle_db * 0.92 + inst_erle * 0.08
                    };
                }
            } else {
                self.single_talk_streak = 0;
            }
        }
    }
}
