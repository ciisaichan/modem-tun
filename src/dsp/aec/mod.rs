//! Adaptive Acoustic Echo Canceller (AEC) built for 2-wire full-duplex acoustic modems:
//! FFT bulk-delay estimator, 20-partition PBFDAF-MDF core, Foreground/Background Shadow Filter
//! double-talk protection, and multi-tap room echo channel simulator.

mod filter;
mod room;

#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::Mutex;

use rustfft::num_complex::Complex;
use rustfft::FftPlanner;

use crate::dsp::SAMPLE_RATE;

pub use self::filter::AcousticEchoCanceller;
pub use self::room::RoomEchoChannel;

/// Overlap-save hop size (`128` samples = `2.67 ms` at 48 kHz).
pub const AEC_BLOCK_SIZE: usize = 128;
/// Overlap-save FFT size (`256` points = `2 * B`).
pub const AEC_FFT_SIZE: usize = AEC_BLOCK_SIZE * 2;
/// Default number of frequency-domain partitions (`20 * 128 = 2560` taps = `53.3 ms` active tail).
pub const AEC_DEFAULT_PARTITIONS: usize = 20;
/// Maximum bulk delay searched by the FFT cross-correlator (`120 ms` at 48 kHz).
pub const AEC_MAX_BULK_DELAY_SAMPLES: usize = 5_760;
/// Causal pre-cursor margin subtracted from detected direct-path peak (`1.0 ms`).
pub(super) const BULK_PRE_CURSOR_SAMPLES: usize = 48;
/// Circular delay-line size (power of 2, > `AEC_MAX_BULK_DELAY_SAMPLES + AEC_BLOCK_SIZE`).
pub(super) const DELAY_LINE_CAP: usize = 8_192;
pub(super) const DELAY_LINE_MASK: usize = DELAY_LINE_CAP - 1;
/// Number of active TX/RX samples captured before auto-locking bulk delay during `EC-TRN`.
/// `7680` samples (`160 ms`) gives >33 dB correlation gain across `0..110 ms` delays while
/// leaving the remaining `~520 ms` of `EC-TRN` for zero-stall real-time PBFDAF convergence.
pub(super) const CAL_CAPTURE_SAMPLES: usize = 7_680; // 160 ms at 48 kHz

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
