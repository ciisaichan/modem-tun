//! Cross-platform audio backend abstraction supporting native OS audio APIs via `cpal`
//! (CoreAudio on macOS, WASAPI on Windows, ALSA/PipeWire/PulseAudio on Linux) plus an
//! in-memory 48 kHz Virtual Wire channel simulator with live AWGN SNR simulation.

pub mod coreaudio;
pub mod devices;
pub mod resampler;
pub mod virtual_wire;

use ringbuf::traits::Split;
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use crate::dsp::aec::AecControl;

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
    /// Optional lock-free AEC control handle for Caller (`tx_ch0` ref -> cleans `rx_ch1`).
    pub aec_caller: Option<Arc<AecControl>>,
    /// Optional lock-free AEC control handle for Answerer (`tx_ch1` ref -> cleans `rx_ch0`).
    pub aec_answerer: Option<Arc<AecControl>>,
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
    /// Enable simulated realistic multi-tap room echo + bulk delay in Virtual Wire mono mode.
    pub room_echo_enabled: Arc<AtomicBool>,
    /// Simulated room bulk echo delay in milliseconds (`0..=80 ms`, default `22 ms`).
    pub room_echo_delay_ms: Arc<AtomicU32>,
    /// True only while the GUI `Channel Diag` window is open and displaying AEC impulse response.
    pub aec_ir_preview_requested: Arc<AtomicBool>,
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
            room_echo_enabled: Arc::new(AtomicBool::new(false)),
            room_echo_delay_ms: Arc::new(AtomicU32::new(22)),
            aec_ir_preview_requested: Arc::new(AtomicBool::new(false)),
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

    pub fn get_room_echo_enabled(&self) -> bool {
        self.room_echo_enabled.load(Ordering::Relaxed)
    }

    pub fn set_room_echo_enabled(&self, v: bool) {
        self.room_echo_enabled.store(v, Ordering::Relaxed);
    }

    pub fn get_room_echo_delay_ms(&self) -> u32 {
        self.room_echo_delay_ms.load(Ordering::Relaxed).clamp(0, 80)
    }

    pub fn set_room_echo_delay_ms(&self, ms: u32) {
        self.room_echo_delay_ms
            .store(ms.clamp(0, 80), Ordering::Relaxed);
    }

    pub fn get_aec_ir_preview_requested(&self) -> bool {
        self.aec_ir_preview_requested.load(Ordering::Relaxed)
    }

    pub fn set_aec_ir_preview_requested(&self, v: bool) {
        self.aec_ir_preview_requested.store(v, Ordering::Relaxed);
    }
}

/// Noise-gated, hold-on-silence, dB-slewed soft Automatic Gain Control (AGC) + VU meter tracker.
///
/// Designed specifically for high-PAPR burst QAM/FSK modems:
/// - Targets `0.18` RMS (`~14 dB` peak headroom) so 16-QAM, V.29 16-Star, and 32-Cross QAM
///   outer rings never hard-clip on clean or weak channels.
/// - Uses a **symmetric** active-only RMS integrator (no asymmetric quasi-peak pumping).
/// - **Holds** calibrated gain across idle packet gaps (up to 4 s) instead of resetting toward
///   1.0 between `ping` / TCP packets.
/// - Slews gain multiplicatively in dB (`<= 6 dB/s` up, `<= 12 dB/s` down) with a peak-safe
///   linear gain ceiling (`0.90`) so sudden loud bursts never flat-top clip.
/// - Tracks the UI VU meter independently (`vu_env_sq`) so the meter drops cleanly during silence.
#[derive(Clone, Debug)]
pub struct SoftAgc {
    /// Fast smoothed RMS² exclusively for UI VU meter readout.
    vu_env_sq: f32,
    /// Fast activity detector (~4 ms) gating whether carrier/signal is currently present.
    gate_env_sq: f32,
    /// Unbiased symmetric RMS² updated only while signal is above the noise gate.
    agc_rms_sq: f32,
    /// Consecutive silent samples (used to freeze gain across normal inter-packet gaps).
    silence_samples: u32,
    /// Current linear gain applied to RX samples.
    gain: f32,
}

impl Default for SoftAgc {
    fn default() -> Self {
        Self {
            vu_env_sq: 0.0,
            gate_env_sq: 0.0,
            agc_rms_sq: 0.0,
            silence_samples: 0,
            gain: 1.0,
        }
    }
}

impl SoftAgc {
    /// Process one 48 kHz sample, returning `(processed_sample, vu_rms_before_agc)`.
    #[inline]
    pub fn process(&mut self, sample: f32, user_gain: f32, agc_enabled: bool) -> (f32, f32) {
        let x = sample * user_gain;
        let p = x * x;

        // 1. Dedicated VU meter envelope (~25 ms attack, ~120 ms release); flush denormals to 0.
        let vu_rms = if p == 0.0 && self.vu_env_sq == 0.0 {
            0.0
        } else {
            let vu_alpha = if p > self.vu_env_sq { 0.0008 } else { 0.00018 };
            self.vu_env_sq += vu_alpha * (p - self.vu_env_sq);
            if self.vu_env_sq < 1e-12 {
                self.vu_env_sq = 0.0;
                0.0
            } else {
                self.vu_env_sq.sqrt()
            }
        };

        if !agc_enabled {
            self.gain = 1.0;
            self.agc_rms_sq = 0.0;
            self.gate_env_sq = 0.0;
            self.silence_samples = 0;
            return (x.clamp(-1.0, 1.0), vu_rms);
        }

        // 2. Fast signal-presence noise gate (~4 ms window).
        self.gate_env_sq += 0.005 * (p - self.gate_env_sq);
        const NOISE_GATE_SQ: f32 = 0.007 * 0.007; // -43 dBFS
        // Healthy QAM target band with ±2 dB deadband (`0.18..0.28` RMS -> >= 11.5 dB headroom
        // for 16-QAM, V.29 16-Star, and 32-Cross QAM peaks, zero gain hunting on clean signals).
        const LOW_TARGET_RMS: f32 = 0.20;
        const HIGH_TARGET_RMS: f32 = 0.26;
        const DEADBAND_LO_RMS: f32 = 0.18;
        const DEADBAND_HI_RMS: f32 = 0.28;
        const PEAK_CEILING: f32 = 0.90;
        const HOLD_SILENCE_SAMPLES: u32 = 48_000 * 4; // Hold calibrated gain for 4 s between packets
        // Bounded multiplicative dB slew rates at 48 kHz:
        //   +6 dB/s upward  => 10^(6/20 / 48000) - 1 ~= 0.0000144 per sample
        //  -12 dB/s downward => 1 - 10^(-12/20 / 48000) ~= 0.0000288 per sample
        const UP_MULT: f32 = 1.0 + 0.0000144;
        const DOWN_MULT: f32 = 1.0 - 0.0000288;
        const IDLE_RELAX_MULT: f32 = 0.00001;

        let active = self.gate_env_sq > NOISE_GATE_SQ;
        if active {
            self.silence_samples = 0;
            if self.agc_rms_sq < NOISE_GATE_SQ {
                // Seed quickly on the very first active samples so RMS starts near truth.
                self.agc_rms_sq = self.gate_env_sq;
            } else {
                // True symmetric RMS estimator (~83 ms) — zero quasi-peak bias!
                self.agc_rms_sq += 0.00025 * (p - self.agc_rms_sq);
            }
            let agc_rms = self.agc_rms_sq.sqrt().max(1e-4);
            let out_rms = agc_rms * self.gain;

            if out_rms < DEADBAND_LO_RMS {
                let target_gain = (LOW_TARGET_RMS / agc_rms).clamp(0.20, 8.0);
                self.gain = (self.gain * UP_MULT).min(target_gain);
            } else if out_rms > DEADBAND_HI_RMS {
                let target_gain = (HIGH_TARGET_RMS / agc_rms).clamp(0.20, 8.0);
                self.gain = (self.gain * DOWN_MULT).max(target_gain);
            }
        } else {
            self.silence_samples = self.silence_samples.saturating_add(1);
            if self.silence_samples > HOLD_SILENCE_SAMPLES {
                // Only after >4 s of continuous silence gently drift back toward unity gain.
                self.gain += IDLE_RELAX_MULT * (1.0 - self.gain);
                self.agc_rms_sq *= 0.9999;
            }
        }

        // 3. Peak-safe linear gain ceiling: prevent flat-top clipping IMD on sudden loud bursts.
        let abs_x = x.abs();
        if abs_x * self.gain > PEAK_CEILING {
            self.gain = (PEAK_CEILING / abs_x).max(0.15);
        }

        ((x * self.gain).clamp(-0.98, 0.98), vu_rms)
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
        aec_caller: None,
        aec_answerer: None,
    };
    (endpoints, tx0_c, tx1_c, rx0_p, rx1_p)
}

/// Active running audio backend handle; dropping it cleanly stops streams / threads.
#[allow(dead_code)]
pub enum ActiveAudioHandle {
    CoreAudio(coreaudio::CoreAudioSession),
    VirtualWire(virtual_wire::VirtualWireSession),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ModemPreset, NodeRole};
    use crate::dsp::framing::FLAG_IPV4;
    use crate::dsp::modem::build_tx_rx_modems;

    #[test]
    fn soft_agc_preserves_zero_clipping_and_low_evm_across_modems_and_levels() {
        let presets = [
            ModemPreset::Bell202,
            ModemPreset::V22bis,
            ModemPreset::V29_9600,
            ModemPreset::V32_9600,
            ModemPreset::Vx1HyperBand,
        ];
        // Realistic 576-byte IPv4-sized payload across 31 dB dynamic range (quiet mic to hot overdrive).
        let payload: Vec<u8> = (0..576).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();

        for &preset in &presets {
            for &scale in &[1.0f32, 0.50, 0.20, 0.05, 1.80] {
                let (mut tx, _) = build_tx_rx_modems(preset, NodeRole::Caller);
                let (_, mut rx) = build_tx_rx_modems(preset, NodeRole::Answerer);
                let mut agc = SoftAgc::default();

                // Feed 300 ms idle silence, then 3 frames separated by 600 ms ping-like silence gaps.
                let mut stream = vec![0.0f32; 48_000 * 3 / 10];
                for _ in 0..3 {
                    let frame = tx.modulate_frame(FLAG_IPV4, &payload);
                    stream.extend(frame.iter().map(|&s| s * scale));
                    stream.extend(std::iter::repeat_n(0.0f32, 48_000 * 6 / 10));
                }

                let mut clipped = 0usize;
                let mut out_pcm = Vec::with_capacity(stream.len());
                for &s in &stream {
                    let (y, _vu) = agc.process(s, 1.0, true);
                    if y.abs() >= 0.979 {
                        clipped += 1;
                    }
                    out_pcm.push(y);
                }

                let res = rx.process_samples(&out_pcm);
                let ok_frames = res.frames.iter().filter(|f| f.crc_ok).count();
                let bad_frames = res.frames.iter().filter(|f| !f.crc_ok).count();
                let avg_evm = if res.constellation_points.is_empty() {
                    1.0
                } else {
                    res.constellation_points.iter().map(|p| p.evm).sum::<f32>()
                        / res.constellation_points.len() as f32
                };

                assert_eq!(
                    clipped, 0,
                    "SoftAgc hard-clipped {} samples on {:?} at scale {}",
                    clipped, preset, scale
                );
                assert_eq!(
                    ok_frames, 3,
                    "SoftAgc lost frames on {:?} at scale {} (ok={}, bad={}, evm={:.1}%)",
                    preset,
                    scale,
                    ok_frames,
                    bad_frames,
                    avg_evm * 100.0
                );
                assert_eq!(
                    bad_frames, 0,
                    "SoftAgc caused CRC errors on {:?} at scale {} (evm={:.1}%)",
                    preset,
                    scale,
                    avg_evm * 100.0
                );
                if !preset.is_fsk() {
                    assert!(
                        avg_evm < 0.08,
                        "SoftAgc QAM EVM too high on {:?} at scale {}: {:.1}%",
                        preset,
                        scale,
                        avg_evm * 100.0
                    );
                }
            }
        }
    }
}
