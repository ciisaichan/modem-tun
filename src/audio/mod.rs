//! Cross-platform audio backend abstraction supporting native OS audio APIs via `cpal`
//! (CoreAudio on macOS, WASAPI on Windows, ALSA/PipeWire/PulseAudio on Linux) plus an
//! in-memory 48 kHz Virtual Wire channel simulator with live AWGN SNR simulation.

pub mod coreaudio;
pub mod devices;
pub mod exec_pipe;
pub mod resampler;
pub mod udp_pcm;
pub mod virtual_wire;
pub mod wav_recorder;

use ringbuf::traits::{Observer, Producer, Split};
use ringbuf::wrap::Wrap;
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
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
    /// Enable ITU-T G.711 mu-law 8 kHz VoIP impairment in Virtual Wire mode.
    pub voip_g711_enabled: Arc<AtomicBool>,
    /// Count of mid-frame TX playback underrun events.
    pub tx_underruns: Arc<AtomicU64>,
    /// Count of dropped RX samples due to ring-buffer overrun.
    pub rx_overruns: Arc<AtomicU64>,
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
            voip_g711_enabled: Arc::new(AtomicBool::new(false)),
            tx_underruns: Arc::new(AtomicU64::new(0)),
            rx_overruns: Arc::new(AtomicU64::new(0)),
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

    pub fn get_voip_g711(&self) -> bool {
        self.voip_g711_enabled.load(Ordering::Relaxed)
    }

    pub fn set_voip_g711(&self, v: bool) {
        self.voip_g711_enabled.store(v, Ordering::Relaxed);
    }

    pub fn inc_tx_underruns(&self) {
        self.tx_underruns.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get_tx_underruns(&self) -> u64 {
        self.tx_underruns.load(Ordering::Relaxed)
    }

    pub fn inc_rx_overruns(&self) {
        self.rx_overruns.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get_rx_overruns(&self) -> u64 {
        self.rx_overruns.load(Ordering::Relaxed)
    }

    pub fn reset_xruns(&self) {
        self.tx_underruns.store(0, Ordering::Relaxed);
        self.rx_overruns.store(0, Ordering::Relaxed);
    }
}

/// First-order recursive DC-offset blocker (`~19 Hz` high-pass at `48 kHz`).
///
/// Removes hardware microphone / line-in DC bias (`> 40 dB` DC attenuation) while preserving
/// passband signals (`300 Hz..20 kHz`) within `< 0.02 dB`.
#[derive(Clone, Debug)]
pub struct DcBlocker {
    prev_x: f32,
    prev_y: f32,
    r: f32,
}

impl Default for DcBlocker {
    fn default() -> Self {
        Self::new()
    }
}

impl DcBlocker {
    /// Construct a 48 kHz DC blocker (`r = 0.9975`, ~19 Hz cutoff).
    pub fn new() -> Self {
        Self {
            prev_x: 0.0,
            prev_y: 0.0,
            r: 0.9975,
        }
    }

    /// Filter one sample, flushing denormal IIR tails to zero.
    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let mut y = x - self.prev_x + self.r * self.prev_y;
        if y.abs() < 1e-20 {
            y = 0.0;
        }
        self.prev_x = x;
        self.prev_y = y;
        y
    }
}

const G711_ULAW_BIAS: i32 = 0x84; // 132 = 33 << 2 (ITU-T G.711 Table 2a/2b scaled to 16-bit)
const G711_ULAW_CLIP: i32 = 32_635; // 32767 - 132

/// Encode a normalized linear PCM sample (`-1.0..=1.0`) into an 8-bit ITU-T G.711 mu-law codeword.
#[inline]
pub fn g711_ulaw_encode(sample: f32) -> u8 {
    let pcm = (sample.clamp(-1.0, 1.0) * 32_768.0).round() as i32;
    let (sign, mag) = if pcm < 0 {
        (0x80u8, (-pcm).min(G711_ULAW_CLIP))
    } else {
        (0x00u8, pcm.min(G711_ULAW_CLIP))
    };
    let biased = (mag + G711_ULAW_BIAS) as u16;
    // `biased` lies strictly in `0x0084..=0x7FFF`, so the highest set bit is in `7..=14`.
    let msb = 15 - biased.leading_zeros();
    let exponent = (msb - 7) as u8;
    let mantissa = ((biased >> (exponent + 3)) & 0x0F) as u8;
    !(sign | (exponent << 4) | mantissa)
}

/// Decode an 8-bit ITU-T G.711 mu-law codeword back to a normalized linear PCM sample (`-1.0..=1.0`).
#[inline]
pub fn g711_ulaw_decode(code: u8) -> f32 {
    let u = !code;
    let sign = u & 0x80;
    let exponent = ((u >> 4) & 0x07) as u32;
    let mantissa = (u & 0x0F) as i32;
    let mag = (((mantissa << 3) + G711_ULAW_BIAS) << exponent) - G711_ULAW_BIAS;
    let pcm = if sign != 0 { -mag } else { mag };
    pcm as f32 / 32_768.0
}

/// Linear-phase 121-tap Hamming-windowed sinc anti-alias LPF + exact 6:1 decimator (`48 kHz -> 8 kHz`).
#[derive(Clone, Debug)]
pub(crate) struct Decimator48To8 {
    taps: [f32; Self::TAPS],
    ring: [f32; Self::TAPS * 2],
    pos: usize,
    phase: usize,
}

impl Decimator48To8 {
    const TAPS: usize = 121;
    const CUTOFF_HZ: f64 = 3650.0;
    const SR_HZ: f64 = 48_000.0;

    pub(crate) fn new() -> Self {
        let mut raw = [0.0f64; Self::TAPS];
        let mid = (Self::TAPS - 1) as f64 * 0.5;
        let fc = Self::CUTOFF_HZ / Self::SR_HZ;
        let mut sum = 0.0f64;
        for (i, slot) in raw.iter_mut().enumerate() {
            let m = i as f64 - mid;
            let sinc = if m.abs() < 1e-10 {
                2.0 * fc
            } else {
                (std::f64::consts::TAU * fc * m).sin() / (std::f64::consts::PI * m)
            };
            let w = 0.54
                - 0.46
                    * (std::f64::consts::TAU * i as f64 / (Self::TAPS - 1) as f64).cos();
            let v = sinc * w;
            *slot = v;
            sum += v;
        }
        let inv = 1.0 / sum.max(1e-12);
        let mut taps = [0.0f32; Self::TAPS];
        for i in 0..Self::TAPS {
            taps[i] = (raw[i] * inv) as f32;
        }
        Self {
            taps,
            ring: [0.0; Self::TAPS * 2],
            pos: 0,
            phase: 0,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.ring.fill(0.0);
        self.pos = 0;
        self.phase = 0;
    }

    /// Push one 48 kHz sample; returns `Some(sample_8k)` every 6th sample.
    #[inline]
    pub(crate) fn push(&mut self, x: f32) -> Option<f32> {
        self.ring[self.pos] = x;
        self.ring[self.pos + Self::TAPS] = x;
        self.pos += 1;
        if self.pos == Self::TAPS {
            self.pos = 0;
        }
        self.phase += 1;
        if self.phase < 6 {
            return None;
        }
        self.phase = 0;
        let slice = &self.ring[self.pos..self.pos + Self::TAPS];
        let mut acc = 0.0f32;
        for (s, t) in slice.iter().zip(self.taps.iter()) {
            acc += s * t;
        }
        Some(acc)
    }
}

/// Linear-phase 6-phase polyphase Hamming-windowed sinc interpolator (`8 kHz -> 48 kHz`, 120 taps total).
#[derive(Clone, Debug)]
pub(crate) struct Interpolator8To48 {
    /// Reversed polyphase branch coefficients `[phase 0..6][k 0..20]` aligned with oldest->newest ring slice.
    branches: [[f32; Self::BRANCH_TAPS]; 6],
    ring: [f32; Self::BRANCH_TAPS * 2],
    pos: usize,
}

impl Interpolator8To48 {
    const BRANCH_TAPS: usize = 20;
    const TOTAL_TAPS: usize = 6 * Self::BRANCH_TAPS; // 120
    const CUTOFF_HZ: f64 = 3650.0;
    const SR_HZ: f64 = 48_000.0;

    pub(crate) fn new() -> Self {
        let mut proto = [0.0f64; Self::TOTAL_TAPS];
        let mid = (Self::TOTAL_TAPS - 1) as f64 * 0.5;
        let fc = Self::CUTOFF_HZ / Self::SR_HZ;
        for (k, slot) in proto.iter_mut().enumerate() {
            let m = k as f64 - mid;
            let sinc = if m.abs() < 1e-10 {
                2.0 * fc
            } else {
                (std::f64::consts::TAU * fc * m).sin() / (std::f64::consts::PI * m)
            };
            let w = 0.54
                - 0.46
                    * (std::f64::consts::TAU * k as f64 / (Self::TOTAL_TAPS - 1) as f64).cos();
            *slot = sinc * w;
        }

        let mut branches = [[0.0f32; Self::BRANCH_TAPS]; 6];
        for p in 0..6 {
            let mut sum = 0.0f64;
            for j in 0..Self::BRANCH_TAPS {
                sum += proto[6 * j + p];
            }
            let inv = 1.0 / sum.max(1e-12);
            for j in 0..Self::BRANCH_TAPS {
                // Reverse branch order so oldest sample (`k = 0`) multiplies `h_p[BRANCH_TAPS - 1]`.
                branches[p][Self::BRANCH_TAPS - 1 - j] = (proto[6 * j + p] * inv) as f32;
            }
        }

        Self {
            branches,
            ring: [0.0; Self::BRANCH_TAPS * 2],
            pos: 0,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.ring.fill(0.0);
        self.pos = 0;
    }

    /// Push one 8 kHz sample and emit the 6 phase-continuous 48 kHz output samples.
    #[inline]
    pub(crate) fn push(&mut self, s8k: f32) -> [f32; 6] {
        self.ring[self.pos] = s8k;
        self.ring[self.pos + Self::BRANCH_TAPS] = s8k;
        self.pos += 1;
        if self.pos == Self::BRANCH_TAPS {
            self.pos = 0;
        }
        let slice = &self.ring[self.pos..self.pos + Self::BRANCH_TAPS];
        let mut out = [0.0f32; 6];
        for (p, dst) in out.iter_mut().enumerate() {
            let mut acc = 0.0f32;
            for (s, t) in slice.iter().zip(self.branches[p].iter()) {
                acc += s * t;
            }
            *dst = acc;
        }
        out
    }
}

/// Detects genuine mid-frame TX ring-buffer underruns without flagging normal idle silence,
/// clean end-of-frame silence gaps, or ramped handshake tone endings (e.g. 4 ms `edge_envelope`).
#[derive(Clone, Debug, Default)]
pub(crate) struct TxUnderrunDetector {
    active_samples: u32,
    burst_env: f32,
    quiet_tail: u32,
}

impl TxUnderrunDetector {
    #[inline]
    pub(crate) fn on_pop(&mut self, popped: Option<f32>, params: &LiveAudioParams) -> f32 {
        match popped {
            Some(v) => {
                let abs_v = v.abs();
                let quiet_thresh = (self.burst_env * 0.12).max(0.005);
                if abs_v > quiet_thresh {
                    self.active_samples = self.active_samples.saturating_add(1);
                    self.burst_env = (self.burst_env * 0.9995).max(abs_v);
                    self.quiet_tail = 0;
                } else {
                    self.burst_env *= 0.9995;
                    self.quiet_tail = self.quiet_tail.saturating_add(1);
                    if self.quiet_tail >= 64 {
                        self.active_samples = 0;
                        self.burst_env = 0.0;
                    }
                }
                v
            }
            None => {
                // Only flag an underrun when the ring emptied abruptly mid-waveform:
                // clean 4 ms ramp-outs and modulator guard tails stay below 12% peak for >= 12 samples.
                if self.active_samples >= 32 && self.quiet_tail < 12 {
                    params.inc_tx_underruns();
                }
                self.active_samples = 0;
                self.burst_env = 0.0;
                self.quiet_tail = 0;
                0.0
            }
        }
    }
}

/// Tracks whether an RX ring channel has a live, active consumer before counting contiguous
/// `try_push` overflow episodes as overruns (so unused single-node channels and dropped
/// `NO CARRIER` consumers never generate spurious RX overruns).
#[derive(Clone, Debug)]
pub(crate) struct RxOverrunTracker {
    active: bool,
    prev_occ: usize,
    in_overrun: bool,
}

impl RxOverrunTracker {
    pub(crate) fn new(initially_active: bool) -> Self {
        Self {
            active: initially_active,
            prev_occ: 0,
            in_overrun: false,
        }
    }

    #[inline]
    pub(crate) fn push(
        &mut self,
        prod: &mut HeapProd<f32>,
        sample: f32,
        params: &LiveAudioParams,
    ) {
        // Once the paired `HeapCons` has been dropped (unused single-node channel or `NO CARRIER`
        // teardown), there is no live consumer to overrun.
        if Arc::strong_count(prod.rb_ref()) < 2 {
            self.in_overrun = false;
            return;
        }
        let occ = prod.occupied_len();
        if occ < self.prev_occ {
            self.active = true;
        }
        if prod.try_push(sample).is_ok() {
            self.prev_occ = occ + 1;
            self.in_overrun = false;
        } else if self.active && !self.in_overrun {
            self.in_overrun = true;
            params.inc_rx_overruns();
        }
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
    UdpPcm(udp_pcm::UdpPcmSession),
    ExecPipe(exec_pipe::ExecPipeSession),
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

    #[test]
    fn dc_blocker_removes_constant_bias_without_attenuating_voiceband() {
        let sr = 48_000.0f32;
        let dc_bias = 0.35f32;

        // 1. Constant DC offset rejection (> 40 dB after settling).
        let mut dc = DcBlocker::new();
        let mut last = 0.0f32;
        for _ in 0..12_000 {
            last = dc.process(dc_bias);
        }
        let dc_atten_db = 20.0 * (dc_bias / last.abs().max(1e-12)).log10();
        assert!(
            dc_atten_db > 40.0,
            "DcBlocker DC attenuation too weak: {:.1} dB (residual={:.6})",
            dc_atten_db,
            last
        );

        // 2. Passband preservation across 300 Hz..20 kHz (< 0.1 dB deviation) even with DC bias present.
        for &freq_hz in &[300.0f32, 1_800.0, 10_000.0, 20_000.0] {
            let mut blk = DcBlocker::new();
            let amp = 0.4f32;
            let total = 24_000usize;
            let settle = 12_000usize;
            let mut in_sq = 0.0f64;
            let mut out_sq = 0.0f64;
            let mut out_mean = 0.0f64;
            for n in 0..total {
                let tone = amp * (std::f32::consts::TAU * freq_hz * n as f32 / sr).sin();
                let y = blk.process(dc_bias + tone);
                if n >= settle {
                    in_sq += (tone as f64) * (tone as f64);
                    out_sq += (y as f64) * (y as f64);
                    out_mean += y as f64;
                }
            }
            let count = (total - settle) as f64;
            let in_rms = (in_sq / count).sqrt();
            let out_rms = (out_sq / count).sqrt();
            let gain_err_db = (20.0 * (out_rms / in_rms).log10()).abs();
            let residual_dc = (out_mean / count).abs();
            assert!(
                gain_err_db < 0.1,
                "DcBlocker gain error at {} Hz: {:.4} dB",
                freq_hz,
                gain_err_db
            );
            assert!(
                residual_dc < 1e-3,
                "DcBlocker left residual DC {:.5} at {} Hz",
                residual_dc,
                freq_hz
            );
        }
    }

    #[test]
    fn g711_ulaw_encode_decode_roundtrip_and_snr() {
        // Canonical ITU-T G.711 mu-law codepoints.
        assert_eq!(g711_ulaw_encode(0.0), 0xFF);
        assert_eq!(g711_ulaw_encode(1.0), 0x80);
        assert_eq!(g711_ulaw_encode(-1.0), 0x00);
        assert_eq!(g711_ulaw_decode(0xFF), 0.0);
        assert_eq!(g711_ulaw_decode(0x7F), 0.0);

        // Exact idempotence across all 256 codewords (except -0 -> +0 equivalence).
        for c in 0u8..=255 {
            let decoded = g711_ulaw_decode(c);
            let reencoded = g711_ulaw_encode(decoded);
            if c == 0x7F {
                assert_eq!(reencoded, 0xFF);
            } else {
                assert_eq!(
                    reencoded, c,
                    "G.711 codeword 0x{:02X} decoded to {} and re-encoded to 0x{:02X}",
                    c, decoded, reencoded
                );
            }
        }

        // Roundtrip SNR > 33 dB across wide sine-wave dynamic range.
        for &amp in &[0.05f32, 0.20, 0.50, 0.90] {
            let mut sig_pow = 0.0f64;
            let mut err_pow = 0.0f64;
            for n in 0..8_000 {
                let x = amp * (std::f32::consts::TAU * 1_004.0 * n as f32 / 8_000.0).sin();
                let y = g711_ulaw_decode(g711_ulaw_encode(x));
                let e = (x - y) as f64;
                sig_pow += (x as f64) * (x as f64);
                err_pow += e * e;
            }
            let snr_db = 10.0 * (sig_pow / err_pow.max(1e-15)).log10();
            assert!(
                snr_db > 33.0,
                "G.711 mu-law SNR too low at amp {}: {:.2} dB",
                amp,
                snr_db
            );
        }
    }

    #[test]
    fn xrun_detectors_ignore_idle_and_track_real_events() {
        let params = LiveAudioParams::new(false, 0.0, 55.0, false);

        // 1. TX underrun detector: idle silence & clean end-of-frame gap produce 0 underruns.
        let mut tx_det = TxUnderrunDetector::default();
        for _ in 0..500 {
            let _ = tx_det.on_pop(None, &params);
        }
        assert_eq!(params.get_tx_underruns(), 0);
        for n in 0..200 {
            let s = 0.5 * (n as f32 * 0.2).sin();
            let _ = tx_det.on_pop(Some(s), &params);
        }
        for _ in 0..480 {
            let _ = tx_det.on_pop(Some(0.0), &params);
        }
        for _ in 0..200 {
            let _ = tx_det.on_pop(None, &params);
        }
        assert_eq!(params.get_tx_underruns(), 0);

        // 4 ms `edge_envelope`-ramped handshake tones (single tone, ANSam-like AM, multi-tone comb)
        // plus raw FSK/QAM modulated frames ending directly into `None` must produce 0 underruns.
        let tone_len = 4_800usize; // 100 ms at 48 kHz
        let ramp = 192usize; // 4 ms linear edge_envelope
        for n in 0..tone_len {
            let env = if n < ramp {
                n as f32 / ramp as f32
            } else if n >= tone_len - ramp {
                (tone_len - 1 - n) as f32 / ramp as f32
            } else {
                1.0
            };
            let t = n as f32 / 48_000.0;
            let am = 0.8 + 0.2 * (std::f32::consts::TAU * 15.0 * t).sin();
            let s = 0.55 * am * env * (std::f32::consts::TAU * 2_100.0 * t).sin();
            let _ = tx_det.on_pop(Some(s), &params);
        }
        for _ in 0..200 {
            let _ = tx_det.on_pop(None, &params);
        }
        for &preset in &[ModemPreset::Bell202, ModemPreset::V29_9600, ModemPreset::V32_9600] {
            let (mut tx_mod, _) = build_tx_rx_modems(preset, NodeRole::Caller);
            let frame = tx_mod.modulate_frame(FLAG_IPV4, b"clean frame end check");
            for &s in &frame {
                let _ = tx_det.on_pop(Some(s), &params);
            }
            for _ in 0..200 {
                let _ = tx_det.on_pop(None, &params);
            }
        }
        assert_eq!(
            params.get_tx_underruns(),
            0,
            "4 ms edge_envelope ramp-out and clean modulated frames must not false-trigger TX underrun"
        );

        // Mid-frame abrupt starvation triggers exactly 1 underrun event.
        for n in 0..200 {
            let s = 0.5 * (n as f32 * 0.25).sin();
            let _ = tx_det.on_pop(Some(s), &params);
        }
        for _ in 0..100 {
            let _ = tx_det.on_pop(None, &params);
        }
        assert_eq!(params.get_tx_underruns(), 1);

        // 2. RX overrun tracker ignores unconsumed single-node channel, counts contiguous
        //    overrun episodes while consumer is alive, and stops once consumer is dropped (`NO CARRIER`).
        let (mut unused_p, _unused_c) = HeapRb::<f32>::new(16).split();
        let mut tr_unused = RxOverrunTracker::new(false);
        for _ in 0..32 {
            tr_unused.push(&mut unused_p, 0.1, &params);
        }
        assert_eq!(params.get_rx_overruns(), 0);

        let (mut active_p, mut active_c) = HeapRb::<f32>::new(16).split();
        let mut tr_active = RxOverrunTracker::new(false);
        for _ in 0..8 {
            tr_active.push(&mut active_p, 0.1, &params);
        }
        let _ = ringbuf::traits::Consumer::try_pop(&mut active_c);
        // Fill past capacity continuously: contiguous overflow counts as 1 episode (not per-sample).
        for _ in 0..64 {
            tr_active.push(&mut active_p, 0.1, &params);
        }
        assert_eq!(params.get_rx_overruns(), 1);

        // Once consumer recovers and then overflows again, counts a second episode.
        let _ = ringbuf::traits::Consumer::try_pop(&mut active_c);
        tr_active.push(&mut active_p, 0.1, &params);
        for _ in 0..16 {
            tr_active.push(&mut active_p, 0.1, &params);
        }
        assert_eq!(params.get_rx_overruns(), 2);

        // Dropping consumer (e.g. `NO CARRIER` / `V.42 DISC`) must stop counting overruns immediately.
        drop(active_c);
        for _ in 0..500 {
            tr_active.push(&mut active_p, 0.1, &params);
        }
        assert_eq!(
            params.get_rx_overruns(),
            2,
            "Dropped RX consumer must never increment rx_overruns"
        );

        params.reset_xruns();
        assert_eq!(params.get_tx_underruns(), 0);
        assert_eq!(params.get_rx_overruns(), 0);
    }
}
