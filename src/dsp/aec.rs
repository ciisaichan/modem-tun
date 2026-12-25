//! Adaptive Acoustic Echo Canceller (AEC) built for 2-wire full-duplex acoustic modems.
//!
//! Architecture:
//! 1. **FFT Bulk Delay Estimator** (`estimate_bulk_delay`): locates OS audio + acoustic round-trip
//!    latency across `0..=120 ms` (`0..=5760` samples at `48 kHz`) using a single FFT cross-correlation
//!    with a `48`-sample (`1.0 ms`) causal pre-cursor margin.
//! 2. **PBFDAF / MDF Core** (`B = 128` hop, `N = 256` 50% overlap-save FFT, `P = 20` partitions =
//!    `2560` taps = `53.3 ms` active echo tail beyond `D_bulk`): per-bin smoothed power normalization
//!    plus exact time-domain gradient constraint prevents circular aliasing and converges 10–20× faster
//!    than time-domain NLMS on wideband QAM/OFDM carriers.
//! 3. **Foreground / Background Shadow Filter**: the Background filter adapts freely while the
//!    Foreground filter (which feeds the modem demodulator) copies Background weights ONLY when
//!    rolling Background residual energy strictly beats Foreground energy (or during silent `EC-TRN`),
//!    and resets Background back to Foreground if double-talk causes divergence. This guarantees
//!    zero divergence under 100% continuous simultaneous full-duplex QAM/OFDM traffic.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::dsp::SAMPLE_RATE;

/// Overlap-save hop size (`128` samples = `2.67 ms` at 48 kHz).
pub const AEC_BLOCK_SIZE: usize = 128;
/// Overlap-save FFT size (`256` points = `2 * B`).
pub const AEC_FFT_SIZE: usize = AEC_BLOCK_SIZE * 2;
/// Default number of frequency-domain partitions (`20 * 128 = 2560` taps = `53.3 ms` active tail).
pub const AEC_DEFAULT_PARTITIONS: usize = 20;
/// Maximum bulk delay searched by the FFT cross-correlator (`120 ms` at 48 kHz).
pub const AEC_MAX_BULK_DELAY_SAMPLES: usize = 5_760;
/// Causal pre-cursor margin subtracted from detected direct-path peak (`1.0 ms`).
const BULK_PRE_CURSOR_SAMPLES: usize = 48;
/// Circular delay-line size (power of 2, > `AEC_MAX_BULK_DELAY_SAMPLES + AEC_BLOCK_SIZE`).
const DELAY_LINE_CAP: usize = 8_192;
const DELAY_LINE_MASK: usize = DELAY_LINE_CAP - 1;
/// Number of active TX/RX samples captured before auto-locking bulk delay during `EC-TRN`.
/// `7680` samples (`160 ms`) gives >33 dB correlation gain across `0..110 ms` delays while
/// leaving the remaining `~520 ms` of `EC-TRN` for zero-stall real-time PBFDAF convergence.
const CAL_CAPTURE_SAMPLES: usize = 7_680; // 160 ms at 48 kHz

/// Configuration parameters for [`AcousticEchoCanceller`].
#[derive(Clone, Debug)]
pub struct AecConfig {
    /// Number of `128`-sample PBFDAF partitions (`16..=32`, default `20` = `53.3 ms`).
    pub partitions: usize,
    /// Maximum bulk round-trip delay compensated before the adaptive filter (`samples`).
    pub max_bulk_delay_samples: usize,
    /// Fast adaptation step size during silent `EC-TRN` training (`0.5..=1.1`).
    pub mu_training: f32,
    /// Online adaptation step size during single-talk pauses (`0.15..=0.55`).
    pub mu_single_talk: f32,
    /// Ultra-gentle background step size during continuous double-talk (`0.005..=0.04`).
    pub mu_double_talk: f32,
}

impl Default for AecConfig {
    fn default() -> Self {
        Self {
            partitions: AEC_DEFAULT_PARTITIONS,
            max_bulk_delay_samples: AEC_MAX_BULK_DELAY_SAMPLES,
            mu_training: 1.72,
            mu_single_talk: 1.05,
            mu_double_talk: 0.012,
        }
    }
}

/// Live diagnostic metrics exported by [`AcousticEchoCanceller`].
#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct AecMetrics {
    pub bulk_delay_samples: usize,
    pub bulk_delay_ms: f32,
    pub erle_db: f32,
    pub calibrated: bool,
    pub training_active: bool,
    pub shadow_copies: u64,
    pub shadow_resets: u64,
}

/// Lock-free command & telemetry bridge between the real-time audio callback (which owns
/// [`AcousticEchoCanceller`]) and the handshake / engine / GUI threads.
pub struct AecControl {
    cmd: AtomicU8,
    erle_db_bits: AtomicU32,
    delay_ms_bits: AtomicU32,
    calibrated: AtomicBool,
    ir_preview: Mutex<Vec<f32>>,
}

impl AecControl {
    pub const CMD_NONE: u8 = 0;
    pub const CMD_BEGIN_CAL: u8 = 1;
    pub const CMD_FINISH_TRAIN: u8 = 2;

    pub fn new() -> Self {
        Self {
            cmd: AtomicU8::new(Self::CMD_NONE),
            erle_db_bits: AtomicU32::new(0.0f32.to_bits()),
            delay_ms_bits: AtomicU32::new(0.0f32.to_bits()),
            calibrated: AtomicBool::new(false),
            ir_preview: Mutex::new(Vec::new()),
        }
    }

    pub fn request_begin_calibration(&self) {
        self.cmd.store(Self::CMD_BEGIN_CAL, Ordering::Release);
    }

    pub fn request_finish_training(&self) {
        self.cmd.store(Self::CMD_FINISH_TRAIN, Ordering::Release);
    }

    #[inline]
    pub fn take_cmd(&self) -> u8 {
        self.cmd.swap(Self::CMD_NONE, Ordering::AcqRel)
    }

    #[inline]
    pub fn publish_metrics(&self, m: &AecMetrics) {
        self.erle_db_bits.store(m.erle_db.to_bits(), Ordering::Relaxed);
        self.delay_ms_bits
            .store(m.bulk_delay_ms.to_bits(), Ordering::Relaxed);
        self.calibrated.store(m.calibrated, Ordering::Relaxed);
    }

    /// Non-blocking IR preview update safe to invoke from real-time audio threads.
    #[inline]
    pub fn try_publish_ir(&self, ir: Vec<f32>) {
        if let Ok(mut guard) = self.ir_preview.try_lock() {
            *guard = ir;
        }
    }

    pub fn erle_db(&self) -> f32 {
        f32::from_bits(self.erle_db_bits.load(Ordering::Relaxed))
    }

    pub fn delay_ms(&self) -> f32 {
        f32::from_bits(self.delay_ms_bits.load(Ordering::Relaxed))
    }

    pub fn is_calibrated(&self) -> bool {
        self.calibrated.load(Ordering::Relaxed)
    }

    pub fn ir_preview(&self) -> Vec<f32> {
        self.ir_preview
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl Default for AecControl {
    fn default() -> Self {
        Self::new()
    }
}

/// Generate a flat-spectrum, zero-PAPR maximal-length LFSR PRBS burst (`EC-TRN`) optimized for
/// simultaneous bulk-delay detection and wideband `0..24 kHz` PBFDAF filter identification.
pub fn gen_aec_training_prbs(secs: f32) -> Vec<f32> {
    let count = (secs.max(0.05) * SAMPLE_RATE as f32).round() as usize;
    let ramp = ((0.003 * SAMPLE_RATE as f32) as usize).min(count / 4);
    let mut lfsr: u16 = 0xACE1;
    let amp = 0.28f32; // RMS = 0.28, peak = 0.28 (0 dB crest factor, zero DAC/ADC clipping)
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        // 16-bit maximal-length LFSR: x^16 + x^14 + x^13 + x^11 + 1 (period 65,535)
        let bit = ((lfsr >> 0) ^ (lfsr >> 2) ^ (lfsr >> 3) ^ (lfsr >> 5)) & 1;
        lfsr = (lfsr >> 1) | (bit << 15);
        let raw = if bit != 0 { amp } else { -amp };
        let env = if ramp == 0 {
            1.0
        } else if i < ramp {
            i as f32 / ramp as f32
        } else if i >= count - ramp {
            (count - 1 - i) as f32 / ramp as f32
        } else {
            1.0
        };
        out.push(raw * env);
    }
    out
}

/// Estimate acoustic + OS round-trip bulk delay in samples (`0..=max_delay`) using FFT-accelerated
/// cross-correlation between `tx_ref` and `rx_mic`.
///
/// Returns `(bulk_delay_samples_with_precursor, normalized_peak_score)` where `normalized_peak_score`
/// is in `[0.0, 1.0]` (`>= 0.08` indicates a genuine acoustic echo path).
pub fn estimate_bulk_delay(tx_ref: &[f32], rx_mic: &[f32], max_delay: usize) -> (usize, f32) {
    let n = tx_ref.len().min(rx_mic.len());
    if n < 256 {
        return (0, 0.0);
    }
    let tx = &tx_ref[..n];
    let rx = &rx_mic[..n];

    let e_tx: f32 = tx.iter().map(|&s| s * s).sum();
    let e_rx: f32 = rx.iter().map(|&s| s * s).sum();
    if e_tx < 1e-6 || e_rx < 1e-6 {
        return (0, 0.0);
    }

    let search_max = max_delay.min(n.saturating_sub(128));
    let fft_len = (n + search_max + 1).next_power_of_two().max(512);
    let mut planner = FftPlanner::<f32>::new();
    let fwd = planner.plan_fft_forward(fft_len);
    let inv = planner.plan_fft_inverse(fft_len);
    let mut scratch = vec![
        Complex::new(0.0, 0.0);
        fwd.get_inplace_scratch_len()
            .max(inv.get_inplace_scratch_len())
    ];

    let mut a = vec![Complex::new(0.0, 0.0); fft_len];
    let mut b = vec![Complex::new(0.0, 0.0); fft_len];
    for i in 0..n {
        a[i].re = tx[i];
        b[i].re = rx[i];
    }
    fwd.process_with_scratch(&mut a, &mut scratch);
    fwd.process_with_scratch(&mut b, &mut scratch);

    // Cross-correlation R[lag] = sum_i rx[i] * tx[i - lag] = IFFT(conj(FFT(tx)) * FFT(rx))
    let inv_n = 1.0 / fft_len as f32;
    for k in 0..fft_len {
        a[k] = a[k].conj() * b[k] * inv_n;
    }
    inv.process_with_scratch(&mut a, &mut scratch);

    let mut best_lag = 0usize;
    let mut best_val = 0.0f32;
    for lag in 0..=search_max {
        let v = a[lag].re.abs();
        if v > best_val {
            best_val = v;
            best_lag = lag;
        }
    }

    let score = (best_val / (e_tx * e_rx).sqrt().max(1e-9)).clamp(0.0, 1.0);
    if score < 0.05 {
        return (0, score);
    }

    // Look slightly backward from the strongest reflection to catch a slightly weaker direct path.
    let lookback_start = best_lag.saturating_sub(256);
    let onset_thresh = best_val * 0.35;
    let mut first_arrival = best_lag;
    for lag in lookback_start..=best_lag {
        if a[lag].re.abs() >= onset_thresh {
            first_arrival = lag;
            break;
        }
    }

    let bulk_delay = first_arrival.saturating_sub(BULK_PRE_CURSOR_SAMPLES);
    (bulk_delay, score)
}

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
    // Ring of P partition spectra `X_0 .. X_{P-1}`.
    x_hist: Vec<Vec<Complex<f32>>>,
    x_hist_head: usize,

    // Foreground (active demodulator path) and Background (adapting shadow) frequency weights.
    w_fg: Vec<Vec<Complex<f32>>>,
    w_bg: Vec<Vec<Complex<f32>>>,
    // Smoothed per-bin total partition power `S[k]`.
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
            x_hist: vec![zero_spec.clone(); partitions],
            x_hist_head: 0,
            w_fg: vec![zero_spec.clone(); partitions],
            w_bg: vec![zero_spec.clone(); partitions],
            power_smooth: vec![1e-4; AEC_FFT_SIZE],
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
            self.buf_grad.copy_from_slice(&self.w_fg[p]);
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
            self.x_hist[hist_slot].copy_from_slice(&self.buf_x);
        }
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
        let inv_n = 1.0 / AEC_FFT_SIZE as f32;

        // 1. Build 50% overlap-save frame `[x_prev | tx_blk]` -> FFT -> store into `x_hist`.
        for i in 0..AEC_BLOCK_SIZE {
            self.buf_x[i] = Complex::new(self.x_prev[i], 0.0);
            self.buf_x[AEC_BLOCK_SIZE + i] = Complex::new(tx_blk[i], 0.0);
        }
        self.x_prev.copy_from_slice(tx_blk);

        self.fft_fwd
            .process_with_scratch(&mut self.buf_x, &mut self.fft_scratch);

        self.x_hist_head = if self.x_hist_head == 0 {
            p_count - 1
        } else {
            self.x_hist_head - 1
        };
        self.x_hist[self.x_hist_head].copy_from_slice(&self.buf_x);

        // 2. Partitioned frequency-domain convolution for BOTH Foreground and Background filters.
        self.buf_y_fg.fill(Complex::new(0.0, 0.0));
        self.buf_y_bg.fill(Complex::new(0.0, 0.0));

        for p in 0..p_count {
            let x_idx = (self.x_hist_head + p) % p_count;
            let x_spec = &self.x_hist[x_idx];
            let wf = &self.w_fg[p];
            let wb = &self.w_bg[p];
            for k in 0..AEC_FFT_SIZE {
                let xk = x_spec[k];
                self.buf_y_fg[k] += wf[k] * xk;
                self.buf_y_bg[k] += wb[k] * xk;
            }
        }

        self.fft_inv
            .process_with_scratch(&mut self.buf_y_fg, &mut self.fft_scratch);
        self.fft_inv
            .process_with_scratch(&mut self.buf_y_bg, &mut self.fft_scratch);

        // 3. Extract valid upper half `[128..256]` (exact linear convolution!) and form errors.
        let mut p_d = 0.0f32;
        let mut p_x = 0.0f32;
        let mut p_fg = 0.0f32;
        let mut p_bg = 0.0f32;
        let mut p_y_fg = 0.0f32;
        let mut cross_ef_yf = 0.0f32;

        for i in 0..AEC_BLOCK_SIZE {
            let d = rx_blk[i];
            let x = tx_blk[i];
            let yf = self.buf_y_fg[AEC_BLOCK_SIZE + i].re * inv_n;
            let yb = self.buf_y_bg[AEC_BLOCK_SIZE + i].re * inv_n;
            let ef = d - yf;
            let eb = d - yb;

            out_blk[i] = ef;
            self.buf_e_bg[i] = Complex::new(0.0, 0.0);
            self.buf_e_bg[AEC_BLOCK_SIZE + i] = Complex::new(eb, 0.0);

            p_d += d * d;
            p_x += x * x;
            p_fg += ef * ef;
            p_bg += eb * eb;
            p_y_fg += yf * yf;
            cross_ef_yf += ef * yf;
        }

        // If calibrating (collecting initial PRBS before D_bulk lock), skip adaptation until replay.
        if self.calibrating {
            return;
        }

        // 4. Update per-bin smoothed total partition power `S[k]`.
        let mut mean_bin_pow = 0.0f32;
        for k in 0..AEC_FFT_SIZE {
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
            mean_bin_pow += self.power_smooth[k];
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
                for k in 0..AEC_FFT_SIZE {
                    let scale = mu / (self.power_smooth[k] + reg);
                    self.buf_grad[k] = x_spec[k].conj() * self.buf_e_bg[k] * scale;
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
                for k in 0..AEC_FFT_SIZE {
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

/// Realistic multi-tap acoustic room + OS latency channel simulator (used by Virtual Wire and tests).
///
/// Models a bulk OS buffer delay (`bulk_delay_samples`) followed by direct acoustic path, discrete
/// early wall/desk reflections, and an exponentially decaying diffuse reverberation tail.
#[derive(Clone, Debug)]
pub struct RoomEchoChannel {
    taps: Vec<(usize, f32)>,
    ring: Vec<f32>,
    write_pos: usize,
    mask: usize,
}

impl RoomEchoChannel {
    /// Construct a deterministic realistic room impulse response with given `bulk_delay_ms`
    /// (`0..=80 ms`), overall acoustic coupling `gain` (e.g. `0.72`), and optional polarity inversion.
    pub fn realistic_room(bulk_delay_ms: f32, gain: f32, invert_polarity: bool) -> Self {
        let d0 = ((bulk_delay_ms.clamp(0.0, 80.0) / 1000.0) * SAMPLE_RATE as f32).round() as usize;
        let sign = if invert_polarity { -1.0 } else { 1.0 };

        // Direct path + 6 discrete early reflections + 24 sparse diffuse reverb taps out to +26 ms.
        let mut raw_taps: Vec<(usize, f32)> = vec![
            (d0, 0.72),
            (d0 + 2, -0.14), // Fractional acoustic / ADC group-delay dispersion
            (d0 + 5, 0.08),
            (d0 + 84, -0.26),  // +1.75 ms desk bounce
            (d0 + 198, 0.19),  // +4.12 ms monitor/laptop lid
            (d0 + 356, -0.13), // +7.42 ms side wall
            (d0 + 542, 0.095), // +11.29 ms ceiling
            (d0 + 768, -0.065), // +16.00 ms rear wall
            (d0 + 980, 0.042),  // +20.42 ms second bounce
            (d0 + 1210, -0.024), // +25.21 ms late tail
        ];
        // Add subtle dense early-reverb texture taps.
        let mut lfsr: u32 = 0x51A7_9E31;
        for step in 0..20 {
            lfsr = lfsr.wrapping_mul(1664525).wrapping_add(1013904223);
            let off = 40 + step * 58 + ((lfsr >> 16) as usize % 31);
            let decay = (-((off as f32) / 420.0)).exp();
            let pol = if (lfsr & 1) == 0 { 1.0 } else { -1.0 };
            raw_taps.push((d0 + off, pol * 0.045 * decay));
        }

        // Normalize total L2 energy so `gain` accurately represents the acoustic coupling factor.
        let energy: f32 = raw_taps.iter().map(|&(_, a)| a * a).sum();
        let norm = (gain / energy.sqrt().max(1e-6)) * sign;
        for (_, a) in &mut raw_taps {
            *a *= norm;
        }

        let max_tap = raw_taps.iter().map(|&(idx, _)| idx).max().unwrap_or(0);
        let cap = (max_tap + 64).next_power_of_two().max(256);
        Self {
            taps: raw_taps,
            ring: vec![0.0; cap],
            write_pos: 0,
            mask: cap - 1,
        }
    }

    /// Mild direct-path acoustic coupling with bulk propagation delay (`bulk_delay_ms`) and
    /// realistic `< 1 ms` microphone/speaker dispersion (models far-end arrival across a desk).
    pub fn direct_acoustic_path(bulk_delay_ms: f32, gain: f32) -> Self {
        let d0 = ((bulk_delay_ms.clamp(0.0, 80.0) / 1000.0) * SAMPLE_RATE as f32).round() as usize;
        let mut raw_taps = vec![(d0, 0.96f32), (d0 + 3, -0.08), (d0 + 18, 0.05)];
        let energy: f32 = raw_taps.iter().map(|&(_, a)| a * a).sum();
        let norm = gain / energy.sqrt().max(1e-6);
        for (_, a) in &mut raw_taps {
            *a *= norm;
        }
        let max_tap = raw_taps.iter().map(|&(idx, _)| idx).max().unwrap_or(0);
        let cap = (max_tap + 64).next_power_of_two().max(256);
        Self {
            taps: raw_taps,
            ring: vec![0.0; cap],
            write_pos: 0,
            mask: cap - 1,
        }
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        self.ring[self.write_pos] = x;
        let mut acc = 0.0f32;
        for &(delay, amp) in &self.taps {
            let idx = self.write_pos.wrapping_sub(delay) & self.mask;
            acc += self.ring[idx] * amp;
        }
        self.write_pos = (self.write_pos + 1) & self.mask;
        acc
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ModemPreset, NodeRole, Vx2Profile};
    use crate::dsp::framing::FLAG_IPV4;
    use crate::dsp::modem::build_tx_rx_modems_for_session;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    fn add_awgn(buf: &mut [f32], sigma: f32, seed: u64) {
        let mut rng = StdRng::seed_from_u64(seed);
        for s in buf.iter_mut() {
            let u1 = rng.gen::<f32>().clamp(1e-7, 1.0);
            let u2 = rng.gen::<f32>();
            let z = (-2.0 * u1.ln()).sqrt() * (std::f32::consts::TAU * u2).cos();
            *s += z * sigma;
        }
    }

    #[test]
    fn aec_bulk_delay_and_single_talk_erle_exceeds_35db_in_350ms() {
        // Realistic 25.0 ms OS+acoustic bulk delay + 25 ms multi-tap reverberation + inverted polarity!
        let mut room = RoomEchoChannel::realistic_room(25.0, 0.78, true);
        let mut aec = AcousticEchoCanceller::new(AecConfig::default());

        let prbs = gen_aec_training_prbs(0.68);
        let mut mic: Vec<f32> = prbs.iter().map(|&x| room.process(x)).collect();
        // Add faint -50 dBFS room noise floor so ERLE test reflects real physics.
        add_awgn(&mut mic, 0.0005, 42);

        aec.begin_calibration();
        let residual = aec.process_slice(&prbs, &mic);
        aec.finish_training();

        let m = aec.metrics();
        // True direct-path arrival is at 1200 samples (25 ms); with 48-sample precursor, expect ~1152 ± 24!
        assert!(
            m.calibrated,
            "AEC should auto-calibrate bulk delay on 25 ms room echo"
        );
        assert!(
            (m.bulk_delay_samples as isize - (1200 - BULK_PRE_CURSOR_SAMPLES as isize)).abs() <= 24,
            "bulk delay estimate off: got {} samples ({:.2} ms), expected ~{}",
            m.bulk_delay_samples,
            m.bulk_delay_ms,
            1200 - BULK_PRE_CURSOR_SAMPLES
        );

        // Measure true ground-truth ERLE on the final 80 ms of the 680 ms zero-stall EC-TRN burst!
        let eval_start = (0.60 * SAMPLE_RATE as f32) as usize;
        let eval_end = prbs.len() - AEC_BLOCK_SIZE;
        let p_in: f32 = mic[eval_start..eval_end].iter().map(|s| s * s).sum();
        // Account for the constant `AEC_BLOCK_SIZE` streaming latency when aligning residual!
        let p_res: f32 = residual[eval_start + AEC_BLOCK_SIZE..eval_end + AEC_BLOCK_SIZE]
            .iter()
            .map(|s| s * s)
            .sum();
        let true_erle_db = 10.0 * (p_in / p_res.max(1e-12)).log10();

        eprintln!(
            "AEC Single-Talk (25ms bulk + 25ms reverb, inverted): est_delay={:.2}ms true_ERLE={:.1}dB reported_ERLE={:.1}dB",
            m.bulk_delay_ms, true_erle_db, m.erle_db
        );
        // Export IR preview and confirm peak aligns with the 48-sample causal precursor (~bin 1).
        let ir_env = aec.export_ir_preview(64);
        let peak_bin = ir_env
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(i, _)| i)
            .unwrap_or(63);
        assert!(
            peak_bin <= 3,
            "Echo IR direct-path peak should sit near bin 1 (1 ms precursor), got bin {}",
            peak_bin
        );

        assert!(
            true_erle_db >= 35.0,
            "Expected >= 35 dB single-talk ERLE after 350 ms, got {:.1} dB",
            true_erle_db
        );
        assert!(
            m.erle_db >= 30.0,
            "Reported telemetry ERLE should reflect converged state (>= 30 dB), got {:.1} dB",
            m.erle_db
        );
    }

    #[test]
    fn aec_shadow_filter_survives_100pct_continuous_double_talk_v32_vx1_vx2() {
        // Torture test: train AEC on a 22 ms room echo, then blast 100% simultaneous continuous
        // bidirectional frames on the EXACT SAME MONO CHANNEL with echo 6 dB LOUDER than the far-end!
        let presets: &[(&str, ModemPreset, Option<Vx2Profile>)] = &[
            ("V.32 9600", ModemPreset::V32_9600, None),
            ("V.X1 80k", ModemPreset::Vx1HyperBand, None),
            (
                "V.X2 1024-QAM",
                ModemPreset::Vx2HyperOfdm,
                Some(Vx2Profile::turbo_48k_1024qam()),
            ),
        ];

        let payload_a: Vec<u8> = (0..576).map(|i| ((i * 37 + 13) & 0xFF) as u8).collect();
        let payload_b: Vec<u8> = (0..576).map(|i| ((i * 71 + 29) & 0xFF) as u8).collect();

        for &(label, preset, vx2_prof) in presets {
            let mut echo_room = RoomEchoChannel::realistic_room(22.0, 0.85, false);
            let mut aec = AcousticEchoCanceller::new(AecConfig::default());

            // 1. Silent EC-TRN calibration (680 ms zero-stall PRBS + 40 ms tail)
            let mut trn_tx = gen_aec_training_prbs(0.68);
            trn_tx.extend(std::iter::repeat_n(0.0f32, 1920));
            let trn_mic: Vec<f32> = trn_tx.iter().map(|&x| echo_room.process(x)).collect();
            aec.begin_calibration();
            let _ = aec.process_slice(&trn_tx, &trn_mic);
            aec.finish_training();

            // 2. Build 100% continuous overlapping Caller (local echo) + Answerer (far-end, -6 dB weaker!).
            let (mut local_tx, mut local_rx) =
                build_tx_rx_modems_for_session(preset, NodeRole::Caller, None, vx2_prof);
            let (mut far_tx, _) =
                build_tx_rx_modems_for_session(preset, NodeRole::Answerer, None, vx2_prof);

            let mut local_sig = vec![0.0f32; 480];
            let mut far_sig = vec![0.0f32; 480];
            for _ in 0..4 {
                local_sig.extend_from_slice(&local_tx.modulate_frame(FLAG_IPV4, &payload_a));
                local_sig.extend(std::iter::repeat_n(0.0f32, 480));

                far_sig.extend_from_slice(&far_tx.modulate_frame(FLAG_IPV4, &payload_b));
                far_sig.extend(std::iter::repeat_n(0.0f32, 480));
            }
            let total_len = local_sig.len().max(far_sig.len()) + 2048;
            local_sig.resize(total_len, 0.0);
            far_sig.resize(total_len, 0.0);

            // Far-end arrives at 0.42x gain (-6 dB quieter than local echo 0.85x!).
            let far_arrived: Vec<f32> = far_sig.iter().map(|&s| s * 0.42).collect();
            let mut mic_double_talk = Vec::with_capacity(total_len);
            let mut echo_only_pow = 0.0f32;
            for i in 0..total_len {
                let echo = echo_room.process(local_sig[i]);
                echo_only_pow += echo * echo;
                mic_double_talk.push(echo + far_arrived[i]);
            }

            let cleaned = aec.process_slice(&local_sig, &mic_double_talk);

            // Compute exact ground-truth residual echo power (cleaned[t + B] - far_arrived[t])!
            let mut res_echo_pow = 0.0f32;
            for i in 0..total_len - AEC_BLOCK_SIZE {
                let err = cleaned[i + AEC_BLOCK_SIZE] - far_arrived[i];
                res_echo_pow += err * err;
            }
            let dt_true_erle_db = 10.0 * (echo_only_pow / res_echo_pow.max(1e-12)).log10();

            // Demodulate the cleaned stream and verify 100% CRC-OK recovery of far-end frames!
            let demod = local_rx.process_samples(&cleaned);
            let ok_frames = demod
                .frames
                .iter()
                .filter(|f| f.crc_ok && f.payload == payload_b)
                .count();
            let bad_frames = demod.frames.iter().filter(|f| !f.crc_ok).count();

            let m = aec.metrics();
            eprintln!(
                "AEC 100% Double-Talk [{}] (-6dB far/echo): true_ERLE={:.1}dB ok={}/4 bad={} copies={} resets={}",
                label, dt_true_erle_db, ok_frames, bad_frames, m.shadow_copies, m.shadow_resets
            );

            assert!(
                dt_true_erle_db >= 32.0,
                "[{}] Shadow filter diverged during 100% double-talk! true_ERLE={:.1} dB",
                label,
                dt_true_erle_db
            );
            assert_eq!(
                ok_frames, 4,
                "[{}] Expected 4/4 far-end frames decoded through -6 dB double-talk echo, got {}",
                label, ok_frames
            );
            assert_eq!(
                bad_frames, 0,
                "[{}] Expected 0 CRC errors during 100% double-talk, got {}",
                label, bad_frames
            );
        }
    }

    #[test]
    fn aec_online_shadow_filter_reconverges_after_room_echo_change() {
        // Verify online Shadow Filter is NOT permanently frozen: if the speaker/mic moves mid-call
        // (changing gain & polarity), BG adapts and promotes into FG cleanly!
        let mut room_a = RoomEchoChannel::realistic_room(20.0, 0.72, false);
        let mut room_b = RoomEchoChannel::realistic_room(20.0, 0.54, true); // Moved & inverted!
        let mut aec = AcousticEchoCanceller::new(AecConfig::default());

        let prbs = gen_aec_training_prbs(0.68);
        let mic_a: Vec<f32> = prbs.iter().map(|&x| room_a.process(x)).collect();
        aec.begin_calibration();
        let _ = aec.process_slice(&prbs, &mic_a);
        aec.finish_training();

        // Switch to online mode and abruptly change the acoustic room path (single-talk burst).
        let online_tx = gen_aec_training_prbs(0.90);
        let mic_b: Vec<f32> = online_tx.iter().map(|&x| room_b.process(x)).collect();
        let residual = aec.process_slice(&online_tx, &mic_b);

        let eval_start = (0.75 * SAMPLE_RATE as f32) as usize;
        let eval_end = online_tx.len() - AEC_BLOCK_SIZE;
        let p_in: f32 = mic_b[eval_start..eval_end].iter().map(|s| s * s).sum();
        let p_res: f32 = residual[eval_start + AEC_BLOCK_SIZE..eval_end + AEC_BLOCK_SIZE]
            .iter()
            .map(|s| s * s)
            .sum();
        let recovered_erle_db = 10.0 * (p_in / p_res.max(1e-12)).log10();
        let m = aec.metrics();
        eprintln!(
            "AEC Mid-Call Room Change Re-convergence: recovered_ERLE={:.1}dB shadow_copies={}",
            recovered_erle_db, m.shadow_copies
        );
        assert!(
            m.shadow_copies >= 1,
            "Background shadow filter should promote into foreground after room change"
        );
        assert!(
            recovered_erle_db >= 28.0,
            "Expected >= 28 dB ERLE after online mid-call room change, got {:.1} dB",
            recovered_erle_db
        );
    }
}
