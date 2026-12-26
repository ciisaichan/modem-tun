//! 2048-point Hann-windowed FFT spectrum analyzer for real-time audio visualization.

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

    /// Compute `FFT_BINS` (1024) magnitude values in dB (`-90.0 ..= 0.0`) into `out_db`
    /// with zero heap allocations and an O(N) digital-silence fast path.
    pub fn compute_db_into(&mut self, samples: &[f32], out_db: &mut Vec<f32>) {
        out_db.resize(FFT_BINS, -90.0);

        let len = samples.len().min(FFT_SIZE);
        let src = &samples[samples.len().saturating_sub(len)..];
        let offset = FFT_SIZE - len;

        // Fast silence check: skip 2048-pt FFT completely when the waveform window is silent.
        let mut peak = 0.0f32;
        for &s in src {
            let a = s.abs();
            if a > peak {
                peak = a;
            }
        }
        if peak < 1e-6 {
            out_db.fill(-90.0);
            return;
        }

        for i in 0..offset {
            self.buffer[i] = Complex::new(0.0, 0.0);
        }
        for i in 0..len {
            self.buffer[offset + i] = Complex::new(src[i] * self.window[offset + i], 0.0);
        }

        self.fft.process_with_scratch(&mut self.buffer, &mut self.scratch);

        let norm = 2.0 / (FFT_SIZE as f32 * 0.5);
        for (dst, c) in out_db.iter_mut().zip(self.buffer.iter()).take(FFT_BINS) {
            let mag = c.norm() * norm;
            *dst = if mag > 1e-6 {
                (20.0 * mag.log10()).clamp(-90.0, 0.0)
            } else {
                -90.0
            };
        }
    }

    /// Compute `FFT_BINS` magnitude values in dB (`-90.0 ..= 0.0`) from up to 2048 PCM samples.
    #[allow(dead_code)]
    pub fn compute_db(&mut self, samples: &[f32]) -> Vec<f32> {
        let mut db = Vec::with_capacity(FFT_BINS);
        self.compute_db_into(samples, &mut db);
        db
    }
}

impl Default for SpectrumAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}
