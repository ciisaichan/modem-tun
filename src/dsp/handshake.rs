//! Authentic two-way over-audio ITU-T & Bell dial-up modem handshake protocol engine.
//!
//! Node A (Caller) and Node B (Answerer) physically transmit, detect, and demodulate real
//! telephone signaling across the audio bus (`BlackHole 2ch`, `Virtual Wire`, or real hardware):
//! - ITU-T Q.23 DTMF dialing (`1145141919`) & ringback (`440 + 480 Hz`)
//! - ITU-T V.25 / V.8 `ANSam` (`2100 Hz`, `15 Hz` AM, `450 ms` `180°` phase reversals)
//! - Live ITU-T V.8 `CM` / `JM` capability frames over real **V.21 300 bps** FSK
//! - Era-authentic **Bell 103/202**, **V.22bis (`USB1`/`S1`/`SB1`)**, and **V.32 (`AA`/`AC` 600+3000 Hz)**
//! - Live **ITU-T V.34 `L1/L2` 21-tone 150 Hz comb** line probing (`150..3750 Hz`, omitting
//!   `900, 1200, 1800, 2400 Hz`) with real out-of-tone notch SNR estimation (dB)
//! - Broadband RRC QAM/FSK equalizer training (`TRN`) and genuine `NO CARRIER` timeout handling.

use std::f32::consts::TAU;
use std::f64::consts::TAU as TAU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ringbuf::traits::{Consumer, Producer};

use crate::config::{HandshakeStyle, ModemPreset, NodeRole};
use crate::dsp::framing::FLAG_CTRL;
use crate::dsp::fsk::{FskDemodulator, FskModulator, FskProfile};
use crate::dsp::modem::{build_tx_rx_modems, ModemDemodulator, ModemModulator};
use crate::dsp::SAMPLE_RATE;
use crate::telemetry::SharedTelemetry;

/// Default phone number dialed during the modem handshake sequence.
pub const DIAL_NUMBER: &str = "1145141919";

/// Exact ITU-T V.34 L1/L2 comb tone multipliers (`k * 150 Hz` from 150 Hz to 3750 Hz,
/// omitting `k = 6, 8, 12, 16` i.e. `900, 1200, 1800, 2400 Hz`).
const V34_ACTIVE_HARMONICS: [usize; 21] = [
    1, 2, 3, 4, 5, 7, 9, 10, 11, 13, 14, 15, 17, 18, 19, 20, 21, 22, 23, 24, 25,
];
const V34_NOTCH_HARMONICS: [usize; 4] = [6, 8, 12, 16];

/// Resolved handshake variant determined by `(HandshakeStyle, ModemPreset)`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum HandshakeMode {
    /// Bell 103 / V.21 / Bell 202 era carrier answer + live FSK ACK.
    LegacyFsk,
    /// ITU-T V.22 / V.22bis: 2100 Hz ANS -> USB1 (2400+1800 Hz) -> S1 (1200 Hz) -> SB1.
    V22bis,
    /// ITU-T V.32: 2100 Hz ANS -> AA (1800 Hz) -> AC (600+3000 Hz) -> R1/R2 -> TRN/B1.
    V32,
    /// Iconic ITU-T V.8 + V.34: ANSam -> V.21 CM/JM -> Tone A/B + L1/L2 21-tone comb -> TRN.
    ClassicV8V34,
}

fn resolve_handshake_mode(style: HandshakeStyle, preset: ModemPreset) -> HandshakeMode {
    match style {
        HandshakeStyle::ClassicV8V34 => HandshakeMode::ClassicV8V34,
        HandshakeStyle::Auto | HandshakeStyle::Off => match preset {
            ModemPreset::Bell103 | ModemPreset::V21 | ModemPreset::Bell202 => {
                HandshakeMode::LegacyFsk
            }
            ModemPreset::V22 | ModemPreset::V22bis => HandshakeMode::V22bis,
            ModemPreset::V32_4800 | ModemPreset::V32_9600 => HandshakeMode::V32,
            ModemPreset::V29_9600 => HandshakeMode::ClassicV8V34,
        },
    }
}

/// Outcome returned when a live two-way handshake succeeds.
#[derive(Clone, Debug, Default)]
pub struct HandshakeOutcome {
    #[allow(dead_code)]
    pub measured_snr_db: Option<f32>,
}

// ============================================================================
// ITU-T & Bell Signal Generators (48 kHz Mono PCM)
// ============================================================================

/// Standard ITU-T Q.23 DTMF `(row_hz, col_hz)` tone pairs.
fn dtmf_freqs(digit: char) -> Option<(f32, f32)> {
    match digit {
        '1' => Some((697.0, 1209.0)),
        '2' => Some((697.0, 1336.0)),
        '3' => Some((697.0, 1477.0)),
        '4' => Some((770.0, 1209.0)),
        '5' => Some((770.0, 1336.0)),
        '6' => Some((770.0, 1477.0)),
        '7' => Some((852.0, 1209.0)),
        '8' => Some((852.0, 1336.0)),
        '9' => Some((852.0, 1477.0)),
        '*' => Some((941.0, 1209.0)),
        '0' => Some((941.0, 1336.0)),
        '#' => Some((941.0, 1477.0)),
        _ => None,
    }
}

pub fn gen_dial_tone_and_dtmf(number: &str) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let mut out = Vec::with_capacity(SAMPLE_RATE as usize * 2);
    append_dual_tone(&mut out, 350.0, 440.0, 0.28, 0.42, sr);
    append_silence(&mut out, 0.06, sr);
    for ch in number.chars() {
        if let Some((f1, f2)) = dtmf_freqs(ch) {
            append_dual_tone(&mut out, f1, f2, 0.068, 0.46, sr);
            append_silence(&mut out, 0.036, sr);
        }
    }
    append_silence(&mut out, 0.10, sr);
    out
}

pub fn gen_ringback() -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let mut out = Vec::new();
    append_dual_tone(&mut out, 440.0, 480.0, 0.42, 0.38, sr);
    append_silence(&mut out, 0.12, sr);
    out
}

pub fn gen_single_tone(freq_hz: f32, secs: f32, amp: f32) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let count = (secs * sr) as usize;
    let ramp = (0.004 * sr) as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let env = edge_envelope(i, count, ramp);
        out.push((TAU * freq_hz * i as f32 / sr).sin() * amp * env);
    }
    out
}

pub fn gen_dual_tone(f1: f32, f2: f32, secs: f32, amp: f32) -> Vec<f32> {
    let mut out = Vec::new();
    append_dual_tone(&mut out, f1, f2, secs, amp, SAMPLE_RATE as f32);
    out
}

/// ITU-T V.25 / V.8 `ANSam`: `2100 Hz` carrier optionally AM-modulated at `15 Hz` (20% depth)
/// with exact `180°` phase reversals every `450 ms` to disable PSTN echo cancellers.
pub fn gen_ansam(secs: f32, enable_am_15hz: bool, enable_phase_flips: bool) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let count = (secs * sr) as usize;
    let flip_interval = (0.450 * sr) as usize;
    let ramp = (0.005 * sr) as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let sign = if enable_phase_flips && !(i / flip_interval).is_multiple_of(2) {
            -1.0
        } else {
            1.0
        };
        let am = if enable_am_15hz {
            1.0 + 0.20 * (TAU * 15.0 * i as f32 / sr).sin()
        } else {
            1.0
        };
        let env = edge_envelope(i, count, ramp);
        out.push((TAU * 2100.0 * i as f32 / sr).sin() * 0.42 * sign * am * env);
    }
    out
}

/// ITU-T V.22bis `USB1` (Answerer high-band 2400 Hz unscrambled 1s at 600 Bd -> 2250/2550 Hz
/// spectral pair + `-6 dB` 1800 Hz guard tone).
pub fn gen_v22bis_usb1(secs: f32) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let count = (secs * sr) as usize;
    let ramp = (0.005 * sr) as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let t = i as f32 / sr;
        // 600 Bd +270° (-90°) per symbol shift yields carrier at 2400 - 150 = 2250 Hz + 2400 Hz tone + 1800 Hz guard.
        let s = (TAU * 2400.0 * t).sin() * 0.28
            + (TAU * 2250.0 * t).sin() * 0.14
            + (TAU * 1800.0 * t).sin() * 0.22;
        out.push(s * edge_envelope(i, count, ramp));
    }
    out
}

/// ITU-T V.22bis `S1` signal (100–140 ms double-dibit `00`/`11` alternating ±90° phase pattern).
pub fn gen_v22bis_s1(secs: f32, high_band: bool) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let fc = if high_band { 2400.0 } else { 1200.0 };
    let count = (secs * sr) as usize;
    let sps = (SAMPLE_RATE / 600) as usize;
    let ramp = (0.004 * sr) as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let sym = i / sps;
        let phase_off = if sym.is_multiple_of(2) {
            0.0
        } else {
            std::f32::consts::FRAC_PI_2
        };
        let env = edge_envelope(i, count, ramp);
        out.push((TAU * fc * i as f32 / sr + phase_off).sin() * 0.44 * env);
    }
    out
}

/// ITU-T V.34 Line Probing `L1` (+4 dB boost) + `L2` (nominal power) 21-tone 150 Hz comb
/// (`150..3750 Hz`, omitting `900, 1200, 1800, 2400 Hz`) — the iconic dial-up "BONG" chord!
pub fn gen_v34_l1_l2_comb(l1_secs: f32, l2_secs: f32) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let n_l1 = (l1_secs * sr) as usize;
    let n_l2 = (l2_secs * sr) as usize;
    let total = n_l1 + n_l2;
    let ramp = (0.004 * sr) as usize;

    // Schroder low-crest-factor phase table across the 21 active comb tones.
    let phases: Vec<f32> = (0..V34_ACTIVE_HARMONICS.len())
        .map(|idx| std::f32::consts::PI * (idx as f32) * (idx as f32) / 21.0)
        .collect();

    let mut raw = Vec::with_capacity(total);
    let mut peak = 1e-6f32;
    for i in 0..total {
        let t = i as f32 / sr;
        let mut acc = 0.0f32;
        for (&h, &ph) in V34_ACTIVE_HARMONICS.iter().zip(phases.iter()) {
            let f = (h as f32) * 150.0;
            acc += (TAU * f * t + ph).cos();
        }
        peak = peak.max(acc.abs());
        raw.push(acc);
    }

    let inv_peak = 1.0 / peak;
    for (i, sample) in raw.iter_mut().enumerate() {
        // L1 is transmitted ~4 dB hotter than L2 (mirroring ITU-T V.34 Section 11.2).
        let level = if i < n_l1 { 0.68 } else { 0.44 };
        let env = edge_envelope(i, total, ramp);
        *sample = (*sample * inv_peak) * level * env;
    }
    raw
}

/// Generate a short broadband equalizer training burst (`TRN` / `SB1` / `B1`) using the actual
/// negotiated standard's modulator (RRC QAM or CPFSK) so the FFT & spectrum show authentic training.
pub fn gen_broadband_trn(preset: ModemPreset, role: NodeRole) -> Vec<f32> {
    let (mut tx, _rx) = build_tx_rx_modems(preset, role);
    let len = match preset.bitrate_bps() {
        300 => 10,
        1200 => 36,
        2400 => 72,
        4800 => 140,
        _ => 260,
    };
    let training_ones = vec![0xFFu8; len];
    tx.modulate_frame(FLAG_CTRL, &training_ones)
}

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
    if rms < 0.035 {
        return false;
    }
    let p = dft_power(samples, freq_hz, SAMPLE_RATE as f64);
    (p / (total_e + 1e-9)) >= min_ratio
}

/// Detect whether two tones (e.g. V.32 `AC` `600 + 3000 Hz` or V.22bis `USB1` `2400 + 1800 Hz`)
/// are simultaneously present in the block.
pub fn block_matches_dual_tone(samples: &[f32], f1: f64, f2: f64, min_each_ratio: f32) -> bool {
    let (total_e, rms) = block_energy_and_rms(samples);
    if rms < 0.035 {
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
    if rms < 0.04 {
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
    if rms < 0.035 {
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

// ============================================================================
// Interactive Two-Way Audio Handshake Runners (Caller & Answerer)
// ============================================================================

/// Helper struct providing non-overflowing TX/RX audio I/O during handshake phases.
struct HandshakeIo<'a> {
    tx: &'a mut ringbuf::HeapProd<f32>,
    rx: &'a mut ringbuf::HeapCons<f32>,
    rx_channel_idx: usize,
    is_node_b: bool,
    telemetry: &'a SharedTelemetry,
    stop: &'a Arc<AtomicBool>,
}

impl<'a> HandshakeIo<'a> {
    /// Transmit `samples` while continuously draining `rx` into the visualizer so buffers never stall.
    fn tx_and_drain(&mut self, samples: &[f32]) -> bool {
        let mut idx = 0;
        let mut rx_chunk = [0.0f32; 256];
        while idx < samples.len() {
            if self.stop.load(Ordering::Relaxed) {
                return false;
            }
            let end = (idx + 240).min(samples.len());
            let pushed = self.tx.push_slice(&samples[idx..end]);
            idx += pushed;

            // Drain any pending RX audio into the live oscilloscope & FFT.
            let mut n = 0;
            while n < rx_chunk.len() {
                if let Some(s) = self.rx.try_pop() {
                    rx_chunk[n] = s;
                    n += 1;
                } else {
                    break;
                }
            }
            if n > 0 {
                self.telemetry.push_waveform(self.rx_channel_idx, &rx_chunk[..n]);
            }
            if pushed == 0 {
                thread::sleep(Duration::from_millis(3));
            }
        }
        true
    }

    /// Wait for `ms` milliseconds while draining RX audio into the oscilloscope & FFT.
    fn sleep_and_drain(&mut self, ms: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(ms);
        let mut rx_chunk = [0.0f32; 256];
        while Instant::now() < deadline {
            if self.stop.load(Ordering::Relaxed) {
                return false;
            }
            let mut n = 0;
            while n < rx_chunk.len() {
                if let Some(s) = self.rx.try_pop() {
                    rx_chunk[n] = s;
                    n += 1;
                } else {
                    break;
                }
            }
            if n > 0 {
                self.telemetry.push_waveform(self.rx_channel_idx, &rx_chunk[..n]);
            } else {
                thread::sleep(Duration::from_millis(3));
            }
        }
        true
    }

    /// Pull up to `buf.len()` samples from RX, updating live oscilloscope & FFT.
    fn read_rx_chunk(&mut self, buf: &mut [f32]) -> usize {
        let mut n = 0;
        while n < buf.len() {
            if let Some(s) = self.rx.try_pop() {
                buf[n] = s;
                n += 1;
            } else {
                break;
            }
        }
        if n > 0 {
            self.telemetry.push_waveform(self.rx_channel_idx, &buf[..n]);
        }
        n
    }

    /// Wait until a block predicate matches for `required_hits` consecutive `block_len`-sample blocks.
    fn wait_for_blocks<F>(
        &mut self,
        block_len: usize,
        required_hits: usize,
        timeout: Duration,
        mut matcher: F,
    ) -> Result<(), String>
    where
        F: FnMut(&[f32]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut accum = Vec::with_capacity(block_len * 2);
        let mut chunk = [0.0f32; 256];
        let mut hits = 0usize;

        while Instant::now() < deadline {
            if self.stop.load(Ordering::Relaxed) {
                return Err("Aborted by hang-up".to_string());
            }
            let n = self.read_rx_chunk(&mut chunk);
            if n == 0 {
                thread::sleep(Duration::from_millis(3));
                continue;
            }
            accum.extend_from_slice(&chunk[..n]);
            while accum.len() >= block_len {
                let matched = matcher(&accum[..block_len]);
                accum.drain(0..block_len);
                if matched {
                    hits += 1;
                    if hits >= required_hits {
                        return Ok(());
                    }
                } else {
                    hits = 0;
                }
            }
        }
        Err("Timed out waiting for peer signal".to_string())
    }

    /// Wait for a V.34 21-tone comb and return its median/mean measured SNR (dB).
    fn wait_for_v34_comb(&mut self, timeout: Duration) -> Result<f32, String> {
        let deadline = Instant::now() + timeout;
        let mut accum = Vec::with_capacity(4096);
        let mut chunk = [0.0f32; 256];
        let mut snr_readings = Vec::new();

        while Instant::now() < deadline {
            if self.stop.load(Ordering::Relaxed) {
                return Err("Aborted by hang-up".to_string());
            }
            let n = self.read_rx_chunk(&mut chunk);
            if n == 0 {
                thread::sleep(Duration::from_millis(3));
                continue;
            }
            accum.extend_from_slice(&chunk[..n]);
            while accum.len() >= 1920 {
                if let Some(snr) = analyze_v34_comb_block(&accum[..1920]) {
                    snr_readings.push(snr);
                    if snr_readings.len() >= 4 {
                        let avg = snr_readings.iter().sum::<f32>() / snr_readings.len() as f32;
                        return Ok(avg);
                    }
                } else if !snr_readings.is_empty() && snr_readings.len() >= 2 {
                    let avg = snr_readings.iter().sum::<f32>() / snr_readings.len() as f32;
                    return Ok(avg);
                }
                accum.drain(0..1920);
            }
        }
        Err("Timed out waiting for V.34 L1/L2 comb probe".to_string())
    }

    /// Receive a valid `FLAG_CTRL` handshake frame using the provided live demodulator.
    fn recv_ctrl_frame(
        &mut self,
        demod: &mut dyn ModemDemodulator,
        dir_label: &'static str,
        timeout: Duration,
    ) -> Result<String, String> {
        let deadline = Instant::now() + timeout;
        let mut chunk = [0.0f32; 256];

        while Instant::now() < deadline {
            if self.stop.load(Ordering::Relaxed) {
                return Err("Aborted by hang-up".to_string());
            }
            let n = self.read_rx_chunk(&mut chunk);
            if n == 0 {
                thread::sleep(Duration::from_millis(3));
                continue;
            }
            let out = demod.process_samples(&chunk[..n]);
            if !out.constellation_points.is_empty() {
                self.telemetry
                    .update_node(self.is_node_b, |node| node.push_constellation(&out.constellation_points));
            }
            for frame in out.frames {
                if frame.crc_ok && frame.flags == FLAG_CTRL {
                    let msg = String::from_utf8_lossy(&frame.payload).into_owned();
                    self.telemetry
                        .update_node(self.is_node_b, |node| node.record_rx_ok(frame.payload.len()));
                    self.telemetry.record_packet(
                        dir_label,
                        "CTRL",
                        msg.clone(),
                        frame.payload.len(),
                        frame.airtime_ms,
                        true,
                    );
                    return Ok(msg);
                }
            }
        }
        Err("Timed out waiting for control frame".to_string())
    }

    /// Send a real `FLAG_CTRL` frame using the given modulator (plus short trailing guard silence).
    fn send_ctrl_frame(&mut self, modulator: &mut dyn ModemModulator, text: &str) -> bool {
        let payload = text.as_bytes();
        self.telemetry
            .update_node(self.is_node_b, |node| node.record_tx(payload.len()));
        let mut pcm = modulator.modulate_frame(FLAG_CTRL, payload);
        pcm.extend(std::iter::repeat_n(0.0f32, 360));
        self.tx_and_drain(&pcm)
    }
}

/// Execute the real **Caller (Originate)** two-way over-audio handshake state machine.
#[allow(clippy::too_many_arguments)]
pub fn run_caller_handshake(
    preset: ModemPreset,
    style: HandshakeStyle,
    tx: &mut ringbuf::HeapProd<f32>,
    rx: &mut ringbuf::HeapCons<f32>,
    rx_channel_idx: usize,
    telemetry: &SharedTelemetry,
    stop: &Arc<AtomicBool>,
    wait_answer_timeout: Duration,
) -> Result<HandshakeOutcome, String> {
    let mode = resolve_handshake_mode(style, preset);
    let mut io = HandshakeIo {
        tx,
        rx,
        rx_channel_idx,
        is_node_b: false,
        telemetry,
        stop,
    };

    // Step 0: Dial tone + DTMF 1145141919.
    telemetry.set_handshake_stage(format!("DTMF {}", DIAL_NUMBER));
    telemetry.push_log(format!(
        "Caller: Dialing {} ({:?} handshake for {})...",
        DIAL_NUMBER,
        mode,
        preset.label()
    ));
    let dtmf = gen_dial_tone_and_dtmf(DIAL_NUMBER);
    if !io.tx_and_drain(&dtmf) {
        return Err("Aborted during dialing".to_string());
    }

    match mode {
        HandshakeMode::LegacyFsk => {
            let ans_freq = if preset == ModemPreset::Bell103 {
                2225.0
            } else {
                2100.0
            };
            telemetry.set_handshake_stage(format!("Wait Answer ({:.0} Hz)", ans_freq));
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_single_tone(b, ans_freq, 0.35)
            })
            .map_err(|_| format!("No {:.0} Hz answer tone detected", ans_freq))?;
            telemetry.push_log(format!("Caller: Detected {:.0} Hz answer tone", ans_freq));
            if !io.sleep_and_drain(550) {
                return Err("Aborted".to_string());
            }

            // Exchange live FSK CM/JM confirmation frames.
            telemetry.set_handshake_stage(format!("FSK Sync ({})", preset.label()));
            let mut fsk_tx = FskModulator::new(FskProfile::for_standard(preset, false));
            let mut fsk_rx = FskDemodulator::new(FskProfile::for_standard(preset, true));
            let cm_text = format!("V.8 CM {:?}", preset);

            let mut got_jm = false;
            for attempt in 0..2 {
                if !io.send_ctrl_frame(&mut fsk_tx, &cm_text) {
                    return Err("Aborted".to_string());
                }
                let wait = if preset.bitrate_bps() <= 300 {
                    Duration::from_millis(3800)
                } else {
                    Duration::from_millis(2000)
                };
                if let Ok(jm) = io.recv_ctrl_frame(&mut fsk_rx, "B -> A", wait) {
                    telemetry.push_log(format!("Caller: RX {}", jm));
                    got_jm = true;
                    break;
                }
                if attempt == 0 {
                    telemetry.push_log("Caller: Retrying FSK handshake frame...");
                }
            }
            if !got_jm {
                return Err("FSK handshake ACK timed out".to_string());
            }
            let _ = io.sleep_and_drain(120);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::V22bis => {
            telemetry.set_handshake_stage("Wait V.25 ANS (2100 Hz)");
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_single_tone(b, 2100.0, 0.35)
            })
            .map_err(|_| "No 2100 Hz V.25 answer tone detected".to_string())?;
            telemetry.push_log("Caller: Detected V.25 ANS (2100 Hz)");

            // Detect Answerer's USB1 (2400 Hz + 1800 Hz guard tone).
            telemetry.set_handshake_stage("Wait V.22bis USB1 (2400+1800 Hz)");
            io.wait_for_blocks(960, 3, Duration::from_secs(3), |b| {
                block_matches_dual_tone(b, 2400.0, 1800.0, 0.14)
            })
            .map_err(|_| "No V.22bis USB1 (2400+1800 Hz) detected".to_string())?;
            telemetry.push_log("Caller: Detected V.22bis USB1 (2400 Hz + 1800 Hz guard)");
            if !io.sleep_and_drain(350) {
                return Err("Aborted".to_string());
            }

            // Send S1 (1200 Hz double-dibit 00/11) + live V.22 1200 Hz CM frame.
            telemetry.set_handshake_stage("V.22bis S1 -> SB1");
            let s1 = gen_v22bis_s1(0.14, false);
            if !io.tx_and_drain(&s1) {
                return Err("Aborted".to_string());
            }
            let (mut tx_m, mut rx_m) = build_tx_rx_modems(ModemPreset::V22, NodeRole::Caller);
            let cm = format!("V.22bis S1/CM [{}]", preset.label());
            if !io.send_ctrl_frame(tx_m.as_mut(), &cm) {
                return Err("Aborted".to_string());
            }
            let jm = io
                .recv_ctrl_frame(rx_m.as_mut(), "B -> A", Duration::from_millis(2200))
                .map_err(|_| "V.22bis JM/SB1 response timed out".to_string())?;
            telemetry.push_log(format!("Caller: RX {}", jm));

            // Transmit SB1 scrambled 1s RRC training.
            telemetry.set_handshake_stage("V.22bis SB1 Training");
            let sb1 = gen_broadband_trn(preset, NodeRole::Caller);
            let _ = io.tx_and_drain(&sb1);
            let _ = io.sleep_and_drain(150);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::V32 => {
            telemetry.set_handshake_stage("Wait V.25 ANS (2100 Hz)");
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_single_tone(b, 2100.0, 0.35)
            })
            .map_err(|_| "No 2100 Hz V.25 answer tone detected".to_string())?;
            telemetry.push_log("Caller: Detected V.25 ANS (2100 Hz)");
            if !io.sleep_and_drain(550) {
                return Err("Aborted".to_string());
            }

            // Transmit AA (1800 Hz) and listen for Answerer's AC (600 + 3000 Hz dual-tone).
            telemetry.set_handshake_stage("V.32 AA (1800) -> AC (600+3000)");
            let aa = gen_single_tone(1800.0, 0.34, 0.44);
            if !io.tx_and_drain(&aa) {
                return Err("Aborted".to_string());
            }
            io.wait_for_blocks(960, 3, Duration::from_secs(3), |b| {
                block_matches_dual_tone(b, 600.0, 3000.0, 0.16)
            })
            .map_err(|_| "No V.32 AC (600+3000 Hz) detected".to_string())?;
            telemetry.push_log("Caller: Detected V.32 AC (600 + 3000 Hz)");
            if !io.sleep_and_drain(350) {
                return Err("Aborted".to_string());
            }

            // Live V.32 R1/R2 -> R3/E rate negotiation over V.32 4800 QPSK.
            telemetry.set_handshake_stage("V.32 R1/R2 -> R3/E");
            let (mut tx_m, mut rx_m) = build_tx_rx_modems(ModemPreset::V32_4800, NodeRole::Caller);
            let r1 = format!("V.32 R1/R2 [{}]", preset.label());
            if !io.send_ctrl_frame(tx_m.as_mut(), &r1) {
                return Err("Aborted".to_string());
            }
            let r3 = io
                .recv_ctrl_frame(rx_m.as_mut(), "B -> A", Duration::from_millis(2000))
                .map_err(|_| "V.32 R3/E rate ack timed out".to_string())?;
            telemetry.push_log(format!("Caller: RX {}", r3));

            telemetry.set_handshake_stage("V.32 TRN / B1 Training");
            let trn = gen_broadband_trn(preset, NodeRole::Caller);
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(150);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::ClassicV8V34 => {
            // Phase 1: Wait for Answerer's V.8 ANSam (2100 Hz, 15 Hz AM, 450 ms phase flips).
            telemetry.set_handshake_stage("Wait V.8 ANSam (2100 Hz)");
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_single_tone(b, 2100.0, 0.30)
            })
            .map_err(|_| "No V.8 ANSam (2100 Hz) answer tone detected".to_string())?;
            telemetry.push_log("Caller: Detected V.8 ANSam (2100 Hz, 15 Hz AM)");
            // Wait for ANSam segments to complete so 2-wire / FDD turns stay crisp.
            if !io.sleep_and_drain(950) {
                return Err("Aborted".to_string());
            }

            // Phase 2: Live ITU-T V.8 CM -> JM over real V.21 300 bps FSK!
            telemetry.set_handshake_stage("V.8 CM/JM (V.21 300 bps)");
            let mut v21_tx = FskModulator::new(FskProfile::for_standard(ModemPreset::V21, false));
            let mut v21_rx = FskDemodulator::new(FskProfile::for_standard(ModemPreset::V21, true));
            let cm = format!("V.8 CM {:?}", preset);

            let mut negotiated = false;
            for attempt in 0..2 {
                if !io.send_ctrl_frame(&mut v21_tx, &cm) {
                    return Err("Aborted".to_string());
                }
                if let Ok(jm) = io.recv_ctrl_frame(&mut v21_rx, "B -> A", Duration::from_millis(3800)) {
                    telemetry.push_log(format!("Caller: RX {}", jm));
                    negotiated = true;
                    break;
                }
                if attempt == 0 {
                    telemetry.push_log("Caller: Retrying V.8 CM (V.21 300 bps)...");
                }
            }
            if !negotiated {
                return Err("V.8 JM negotiation timed out".to_string());
            }

            // Phase 3: ITU-T V.34 Line Probing (Tone B 1200 Hz + L1/L2 21-tone 150 Hz comb "BONG-BONG").
            telemetry.set_handshake_stage("V.34 L1/L2 Line Probe");
            let mut probe_tx = gen_single_tone(1200.0, 0.11, 0.42);
            probe_tx.extend_from_slice(&gen_v34_l1_l2_comb(0.16, 0.34));
            if !io.tx_and_drain(&probe_tx) {
                return Err("Aborted".to_string());
            }

            // Listen for Answerer's Tone A + L1/L2 comb and measure real reverse-path SNR!
            let snr_db = io.wait_for_v34_comb(Duration::from_millis(4500))?;
            telemetry.push_log(format!(
                "Caller: V.34 L1/L2 Probe (B->A) measured SNR = {:.1} dB",
                snr_db
            ));
            telemetry.update_node(false, |n| n.measured_snr_db = Some(snr_db));
            if !io.sleep_and_drain(220) {
                return Err("Aborted".to_string());
            }

            // Phase 4: Broadband RRC equalizer & scrambler training (TRN).
            telemetry.set_handshake_stage("V.34 TRN Equalizer");
            let trn = gen_broadband_trn(preset, NodeRole::Caller);
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(160);

            Ok(HandshakeOutcome {
                measured_snr_db: Some(snr_db),
            })
        }
    }
}

/// Execute the real **Answerer (Callee)** two-way over-audio handshake state machine.
#[allow(clippy::too_many_arguments)]
pub fn run_answerer_handshake(
    preset: ModemPreset,
    style: HandshakeStyle,
    tx: &mut ringbuf::HeapProd<f32>,
    rx: &mut ringbuf::HeapCons<f32>,
    rx_channel_idx: usize,
    is_node_b: bool,
    telemetry: &SharedTelemetry,
    stop: &Arc<AtomicBool>,
    wait_ring_timeout: Duration,
) -> Result<HandshakeOutcome, String> {
    let mode = resolve_handshake_mode(style, preset);
    let mut io = HandshakeIo {
        tx,
        rx,
        rx_channel_idx,
        is_node_b,
        telemetry,
        stop,
    };

    // Step 0: Listen on the line for Caller's DTMF dialing tones.
    io.wait_for_blocks(960, 2, wait_ring_timeout, block_matches_dtmf)
        .map_err(|_| "No incoming DTMF call detected".to_string())?;
    telemetry.push_log("Answerer: Incoming DTMF call detected, answering line...");

    // Wait for Caller's remaining DTMF digits to finish (~1.05 s) before ringing back.
    if !io.sleep_and_drain(1050) {
        return Err("Aborted".to_string());
    }
    let ring = gen_ringback();
    if !io.tx_and_drain(&ring) {
        return Err("Aborted".to_string());
    }

    match mode {
        HandshakeMode::LegacyFsk => {
            let ans_freq = if preset == ModemPreset::Bell103 {
                2225.0
            } else {
                2100.0
            };
            let ans = gen_single_tone(ans_freq, 0.85, 0.44);
            if !io.tx_and_drain(&ans) {
                return Err("Aborted".to_string());
            }

            let mut fsk_rx = FskDemodulator::new(FskProfile::for_standard(preset, false));
            let mut fsk_tx = FskModulator::new(FskProfile::for_standard(preset, true));
            let cm = io
                .recv_ctrl_frame(&mut fsk_rx, "A -> B", Duration::from_secs(4))
                .map_err(|_| "Timed out waiting for Caller FSK CM".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", cm));

            let jm = format!("V.8 JM {:?}", preset);
            if !io.send_ctrl_frame(&mut fsk_tx, &jm) {
                return Err("Aborted".to_string());
            }
            let _ = io.sleep_and_drain(120);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::V22bis => {
            // V.25 2100 Hz ANS -> 75 ms silence -> USB1 (2400 + 1800 Hz guard tone).
            let mut ans_usb1 = gen_ansam(0.80, false, false);
            append_silence(&mut ans_usb1, 0.075, SAMPLE_RATE as f32);
            ans_usb1.extend_from_slice(&gen_v22bis_usb1(0.58));
            if !io.tx_and_drain(&ans_usb1) {
                return Err("Aborted".to_string());
            }

            let (mut tx_m, mut rx_m) = build_tx_rx_modems(ModemPreset::V22, NodeRole::Answerer);
            let cm = io
                .recv_ctrl_frame(rx_m.as_mut(), "A -> B", Duration::from_secs(3))
                .map_err(|_| "Timed out waiting for Caller V.22bis S1/CM".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", cm));

            let s1 = gen_v22bis_s1(0.14, true);
            if !io.tx_and_drain(&s1) {
                return Err("Aborted".to_string());
            }
            let jm = format!("V.22bis S1/JM [{}]", preset.label());
            if !io.send_ctrl_frame(tx_m.as_mut(), &jm) {
                return Err("Aborted".to_string());
            }

            let sb1 = gen_broadband_trn(preset, NodeRole::Answerer);
            let _ = io.tx_and_drain(&sb1);
            let _ = io.sleep_and_drain(150);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::V32 => {
            // V.25 2100 Hz ANS with 450 ms phase reversals.
            let ans = gen_ansam(0.90, false, true);
            if !io.tx_and_drain(&ans) {
                return Err("Aborted".to_string());
            }

            // Detect Caller's AA (1800 Hz), reply with classic AC (600 + 3000 Hz dual-tone).
            io.wait_for_blocks(960, 3, Duration::from_secs(3), |b| {
                block_matches_single_tone(b, 1800.0, 0.35)
            })
            .map_err(|_| "No V.32 AA (1800 Hz) detected from Caller".to_string())?;
            telemetry.push_log("Answerer: Detected V.32 AA (1800 Hz), sending AC (600+3000 Hz)");

            let ac = gen_dual_tone(600.0, 3000.0, 0.55, 0.44);
            if !io.tx_and_drain(&ac) {
                return Err("Aborted".to_string());
            }

            let (mut tx_m, mut rx_m) = build_tx_rx_modems(ModemPreset::V32_4800, NodeRole::Answerer);
            let r1 = io
                .recv_ctrl_frame(rx_m.as_mut(), "A -> B", Duration::from_secs(3))
                .map_err(|_| "Timed out waiting for V.32 R1/R2".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", r1));

            let r3 = format!("V.32 R3/E [{}]", preset.label());
            if !io.send_ctrl_frame(tx_m.as_mut(), &r3) {
                return Err("Aborted".to_string());
            }

            let trn = gen_broadband_trn(preset, NodeRole::Answerer);
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(150);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::ClassicV8V34 => {
            // Phase 1: Transmit V.8 ANSam (2100 Hz, 15 Hz AM, 450 ms 180° phase flips, 1.25 s).
            telemetry.push_log("Answerer: TX V.8 ANSam (2100 Hz, 15 Hz AM, 450 ms flips)");
            let ansam = gen_ansam(1.25, true, true);
            if !io.tx_and_drain(&ansam) {
                return Err("Aborted".to_string());
            }

            // Phase 2: Demodulate Caller's real V.8 CM (V.21 300 bps low band) and reply with JM!
            let mut v21_rx = FskDemodulator::new(FskProfile::for_standard(ModemPreset::V21, false));
            let mut v21_tx = FskModulator::new(FskProfile::for_standard(ModemPreset::V21, true));
            let cm = io
                .recv_ctrl_frame(&mut v21_rx, "A -> B", Duration::from_secs(4))
                .map_err(|_| "Timed out waiting for V.8 CM (V.21 300 bps)".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", cm));

            let jm = format!("V.8 JM {:?}", preset);
            if !io.send_ctrl_frame(&mut v21_tx, &jm) {
                return Err("Aborted".to_string());
            }

            // Phase 3: Measure Caller's V.34 L1/L2 21-tone comb SNR, then transmit Tone A + L1/L2 back!
            let snr_db = io.wait_for_v34_comb(Duration::from_millis(4500))?;
            telemetry.push_log(format!(
                "Answerer: V.34 L1/L2 Probe (A->B) measured SNR = {:.1} dB",
                snr_db
            ));
            telemetry.update_node(is_node_b, |n| n.measured_snr_db = Some(snr_db));
            if !io.sleep_and_drain(180) {
                return Err("Aborted".to_string());
            }

            let mut probe_tx = gen_single_tone(2400.0, 0.11, 0.42);
            probe_tx.extend_from_slice(&gen_v34_l1_l2_comb(0.16, 0.34));
            if !io.tx_and_drain(&probe_tx) {
                return Err("Aborted".to_string());
            }

            // Phase 4: Broadband RRC equalizer & scrambler training (TRN).
            let trn = gen_broadband_trn(preset, NodeRole::Answerer);
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(160);

            Ok(HandshakeOutcome {
                measured_snr_db: Some(snr_db),
            })
        }
    }
}

fn append_dual_tone(out: &mut Vec<f32>, f1: f32, f2: f32, secs: f32, amp: f32, sr: f32) {
    let count = (secs * sr) as usize;
    let ramp = (0.004 * sr) as usize;
    for i in 0..count {
        let env = edge_envelope(i, count, ramp);
        let s =
            ((TAU * f1 * i as f32 / sr).sin() + (TAU * f2 * i as f32 / sr).sin()) * 0.5 * amp * env;
        out.push(s);
    }
}

fn append_silence(out: &mut Vec<f32>, secs: f32, sr: f32) {
    out.extend(std::iter::repeat_n(0.0f32, (secs * sr) as usize));
}

#[inline]
fn edge_envelope(idx: usize, total: usize, ramp: usize) -> f32 {
    if ramp == 0 || total == 0 {
        return 1.0;
    }
    let r = ramp.min(total / 2);
    if idx < r {
        idx as f32 / r as f32
    } else if idx >= total - r {
        (total - 1 - idx) as f32 / r as f32
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    fn add_awgn(samples: &mut [f32], snr_db: f32, seed: u64) {
        let sig_pow: f32 = samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32;
        let sigma = (sig_pow / 10.0f32.powf(snr_db / 10.0)).sqrt();
        let mut rng = StdRng::seed_from_u64(seed);
        for s in samples.iter_mut() {
            let u1 = rng.gen::<f32>().clamp(1e-7, 1.0);
            let u2 = rng.gen::<f32>();
            let z = (-2.0 * u1.ln()).sqrt() * (std::f32::consts::TAU * u2).cos();
            *s += z * sigma;
        }
    }

    #[test]
    fn v34_comb_snr_estimator_accuracy() {
        // Test clean comb -> high SNR (>45 dB).
        let clean = gen_v34_l1_l2_comb(0.16, 0.34);
        let clean_snr = analyze_v34_comb_block(&clean[4800..4800 + 1920])
            .expect("clean V.34 comb should be detected");
        assert!(clean_snr > 45.0, "clean comb SNR too low: {:.1}", clean_snr);

        // Test 24 dB AWGN -> estimated SNR within ±3.5 dB of 24 dB.
        let mut noisy = clean.clone();
        add_awgn(&mut noisy, 24.0, 34);
        let mut readings = Vec::new();
        for start in (1920..noisy.len() - 1920).step_by(1920) {
            if let Some(s) = analyze_v34_comb_block(&noisy[start..start + 1920]) {
                readings.push(s);
            }
        }
        assert!(readings.len() >= 5, "should detect noisy comb blocks");
        let avg = readings.iter().sum::<f32>() / readings.len() as f32;
        assert!(
            (avg - 24.0).abs() < 3.5,
            "expected ~24 dB SNR, measured {:.1} dB",
            avg
        );
    }

    #[test]
    fn goertzel_detectors_ansam_v32_ac_and_dtmf() {
        let mut ansam = gen_ansam(0.5, true, true);
        add_awgn(&mut ansam, 15.0, 2100);
        assert!(block_matches_single_tone(&ansam[960..1920], 2100.0, 0.30));
        assert!(!block_matches_single_tone(&ansam[960..1920], 1200.0, 0.30));

        let mut ac = gen_dual_tone(600.0, 3000.0, 0.3, 0.44);
        add_awgn(&mut ac, 15.0, 32);
        assert!(block_matches_dual_tone(&ac[960..1920], 600.0, 3000.0, 0.16));

        let dtmf = gen_dial_tone_and_dtmf(DIAL_NUMBER);
        // First digit starts after 280 ms dial tone + 60 ms silence = 340 ms (~16320 samples).
        assert!(block_matches_dtmf(&dtmf[17000..17960]));
        // Pure white noise must NOT false-trigger ANSam or DTMF.
        let mut noise = vec![0.2f32; 1920];
        add_awgn(&mut noise, -20.0, 999);
        assert!(!block_matches_single_tone(&noise[..960], 2100.0, 0.30));
        assert!(!block_matches_dtmf(&noise[..960]));
    }
}
