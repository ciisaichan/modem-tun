//! Cross-platform audio backend abstraction supporting native OS audio APIs via `cpal`
//! (CoreAudio on macOS, WASAPI on Windows, ALSA/PipeWire/PulseAudio on Linux) plus an
//! in-memory 48 kHz Virtual Wire channel simulator with live AWGN SNR simulation.

pub mod coreaudio;
pub mod virtual_wire;

use ringbuf::traits::Split;
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

/// Capacity of each lock-free audio ring buffer (~2 seconds at 48 kHz).
pub const AUDIO_RING_CAPACITY: usize = 96_000;

/// Real-time lock-free PCM endpoints handed to the DSP TX/RX worker threads.
pub struct AudioEndpoints {
    /// Channel 0 TX producer (Caller TX).
    pub tx_ch0: HeapProd<f32>,
    /// Channel 1 TX producer (Answerer TX).
    pub tx_ch1: HeapProd<f32>,
    /// Channel 0 RX consumer (captured audio from Ch 0 -> Answerer RX).
    pub rx_ch0: HeapCons<f32>,
    /// Channel 1 RX consumer (captured audio from Ch 1 -> Caller RX).
    pub rx_ch1: HeapCons<f32>,
}

/// Shared live audio parameters modified safely from the ImGui thread without locking callbacks.
#[derive(Clone)]
pub struct LiveAudioParams {
    pub monitor_enabled: Arc<AtomicBool>,
    pub monitor_volume_bits: Arc<AtomicU32>,
    pub snr_db_bits: Arc<AtomicU32>,
    pub pstn_filter_enabled: Arc<AtomicBool>,
    pub rx_gain_bits: Arc<AtomicU32>,
    pub rx_agc_enabled: Arc<AtomicBool>,
    pub echo_blank_ms: Arc<AtomicU32>,
    pub rx_rms_ch0_bits: Arc<AtomicU32>,
    pub rx_rms_ch1_bits: Arc<AtomicU32>,
}

impl LiveAudioParams {
    pub fn new(
        monitor_enabled: bool,
        monitor_volume: f32,
        snr_db: f32,
        pstn_filter_enabled: bool,
    ) -> Self {
        Self {
            monitor_enabled: Arc::new(AtomicBool::new(monitor_enabled)),
            monitor_volume_bits: Arc::new(AtomicU32::new(monitor_volume.clamp(0.0, 1.0).to_bits())),
            snr_db_bits: Arc::new(AtomicU32::new(snr_db.clamp(0.0, 60.0).to_bits())),
            pstn_filter_enabled: Arc::new(AtomicBool::new(pstn_filter_enabled)),
            rx_gain_bits: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            rx_agc_enabled: Arc::new(AtomicBool::new(false)),
            echo_blank_ms: Arc::new(AtomicU32::new(260)),
            rx_rms_ch0_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            rx_rms_ch1_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
        }
    }

    pub fn get_pstn_filter(&self) -> bool {
        self.pstn_filter_enabled.load(Ordering::Relaxed)
    }

    pub fn set_pstn_filter(&self, v: bool) {
        self.pstn_filter_enabled.store(v, Ordering::Relaxed);
    }

    pub fn get_monitor_enabled(&self) -> bool {
        self.monitor_enabled.load(Ordering::Relaxed)
    }

    pub fn set_monitor_enabled(&self, v: bool) {
        self.monitor_enabled.store(v, Ordering::Relaxed);
    }

    pub fn get_monitor_volume(&self) -> f32 {
        f32::from_bits(self.monitor_volume_bits.load(Ordering::Relaxed))
    }

    pub fn set_monitor_volume(&self, v: f32) {
        self.monitor_volume_bits
            .store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn get_snr_db(&self) -> f32 {
        f32::from_bits(self.snr_db_bits.load(Ordering::Relaxed))
    }

    pub fn set_snr_db(&self, v: f32) {
        self.snr_db_bits
            .store(v.clamp(0.0, 60.0).to_bits(), Ordering::Relaxed);
    }

    pub fn get_rx_gain(&self) -> f32 {
        f32::from_bits(self.rx_gain_bits.load(Ordering::Relaxed))
    }

    pub fn set_rx_gain(&self, v: f32) {
        self.rx_gain_bits
            .store(v.clamp(0.25, 8.0).to_bits(), Ordering::Relaxed);
    }

    pub fn get_rx_agc(&self) -> bool {
        self.rx_agc_enabled.load(Ordering::Relaxed)
    }

    pub fn set_rx_agc(&self, v: bool) {
        self.rx_agc_enabled.store(v, Ordering::Relaxed);
    }

    pub fn get_echo_blank_ms(&self) -> u32 {
        self.echo_blank_ms.load(Ordering::Relaxed).clamp(50, 600)
    }

    pub fn set_echo_blank_ms(&self, ms: u32) {
        self.echo_blank_ms.store(ms.clamp(50, 600), Ordering::Relaxed);
    }

    pub fn get_rx_rms(&self, ch: usize) -> f32 {
        let bits = if ch == 0 {
            self.rx_rms_ch0_bits.load(Ordering::Relaxed)
        } else {
            self.rx_rms_ch1_bits.load(Ordering::Relaxed)
        };
        f32::from_bits(bits)
    }

    pub fn set_rx_rms(&self, ch: usize, rms: f32) {
        let bits = rms.clamp(0.0, 1.5).to_bits();
        if ch == 0 {
            self.rx_rms_ch0_bits.store(bits, Ordering::Relaxed);
        } else {
            self.rx_rms_ch1_bits.store(bits, Ordering::Relaxed);
        }
    }
}

/// Noise-gated soft Automatic Gain Control (AGC) + VU meter envelope tracker for acoustic mic inputs.
///
/// Boosts quiet remote speaker signals (e.g. `0.02` RMS across a desk) smoothly toward `~0.35` RMS
/// without amplifying room background silence below `0.008` RMS.
#[derive(Clone, Debug)]
pub struct SoftAgc {
    env_sq: f32,
    gain: f32,
}

impl Default for SoftAgc {
    fn default() -> Self {
        Self {
            env_sq: 0.0,
            gain: 1.0,
        }
    }
}

impl SoftAgc {
    /// Process one sample, returning `(processed_sample, smoothed_rms_before_agc)`.
    #[inline]
    pub fn process(&mut self, sample: f32, user_gain: f32, agc_enabled: bool) -> (f32, f32) {
        let x = sample * user_gain;
        let p = x * x;
        // Smooth RMS tracker: ~45 ms attack, ~900 ms release so gain stays rock-steady across
        // 16-QAM / 32-QAM frames even when local FDD self-echo starts or stops mid-frame!
        let alpha = if p > self.env_sq { 0.00045 } else { 0.000022 };
        self.env_sq += alpha * (p - self.env_sq);
        let rms = self.env_sq.sqrt();

        if !agc_enabled {
            self.gain = 1.0;
            return (x.clamp(-1.0, 1.0), rms);
        }

        const TARGET_RMS: f32 = 0.34;
        const NOISE_GATE_RMS: f32 = 0.009;
        let target_gain = if rms > NOISE_GATE_RMS {
            (TARGET_RMS / rms).clamp(0.35, 8.0)
        } else {
            // Gently relax toward 1.0 when silent so ambient room noise is not pumped up.
            1.0
        };
        let g_alpha = if target_gain < self.gain { 0.0005 } else { 0.000018 };
        self.gain += g_alpha * (target_gain - self.gain);
        ((x * self.gain).clamp(-0.98, 0.98), rms)
    }
}

/// Helper allocating the paired lock-free SPSC queues between audio callbacks and DSP workers.
#[allow(clippy::type_complexity)]
pub(crate) fn allocate_ring_pairs() -> (
    AudioEndpoints,
    HeapCons<f32>,
    HeapCons<f32>,
    HeapProd<f32>,
    HeapProd<f32>,
) {
    let (tx0_p, tx0_c) = HeapRb::<f32>::new(AUDIO_RING_CAPACITY).split();
    let (tx1_p, tx1_c) = HeapRb::<f32>::new(AUDIO_RING_CAPACITY).split();
    let (rx0_p, rx0_c) = HeapRb::<f32>::new(AUDIO_RING_CAPACITY).split();
    let (rx1_p, rx1_c) = HeapRb::<f32>::new(AUDIO_RING_CAPACITY).split();

    let endpoints = AudioEndpoints {
        tx_ch0: tx0_p,
        tx_ch1: tx1_p,
        rx_ch0: rx0_c,
        rx_ch1: rx1_c,
    };
    (endpoints, tx0_c, tx1_c, rx0_p, rx1_p)
}

/// Active running audio backend handle; dropping it cleanly stops streams / threads.
#[allow(dead_code)]
pub enum ActiveAudioHandle {
    CoreAudio(coreaudio::CoreAudioSession),
    VirtualWire(virtual_wire::VirtualWireSession),
}
