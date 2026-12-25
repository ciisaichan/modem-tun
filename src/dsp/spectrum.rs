//! 512-point Hann-windowed FFT spectrum analyzer for real-time audio visualization.

use std::f32::consts::TAU;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

pub const FFT_SIZE: usize = 2048;
pub const FFT_BINS: usize = FFT_SIZE / 2;

/// Reusable Hann-windowed FFT analyzer producing dBFS magnitudes across `0..24 kHz`.
pub struct SpectrumAnalyzer {
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    scratch: Vec<Complex<f32>>,
    buffer: Vec<Complex<f32>>,
}

impl SpectrumAnalyzer {
    pub fn new() -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let scratch = vec![Complex::new(0.0, 0.0); fft.get_inplace_scratch_len()];
        let window: Vec<f32> = (0..FFT_SIZE)
            .map(|i| 0.5 * (1.0 - (TAU * i as f32 / (FFT_SIZE - 1) as f32).cos()))
            .collect();
        Self {
            fft,
            window,
            scratch,
            buffer: vec![Complex::new(0.0, 0.0); FFT_SIZE],
        }
    }

    /// Compute `FFT_BINS` (256) magnitude values in dB (`-90.0 ..= 0.0`) from up to 512 PCM samples.
    pub fn compute_db(&mut self, samples: &[f32]) -> Vec<f32> {
        let offset = FFT_SIZE.saturating_sub(samples.len());
        for i in 0..FFT_SIZE {
            let s = if i < offset {
                0.0
            } else {
                samples[i - offset]
            };
            self.buffer[i] = Complex::new(s * self.window[i], 0.0);
        }

        self.fft.process_with_scratch(&mut self.buffer, &mut self.scratch);

        let norm = 2.0 / (FFT_SIZE as f32 * 0.5);
        let mut db = Vec::with_capacity(FFT_BINS);
        for bin in 0..FFT_BINS {
            let mag = self.buffer[bin].norm() * norm;
            let val = if mag > 1e-6 {
                (20.0 * mag.log10()).clamp(-90.0, 0.0)
            } else {
                -90.0
            };
            db.push(val);
        }
        db
    }
}

impl Default for SpectrumAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}
