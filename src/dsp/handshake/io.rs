//! Non-overflowing real-time ring-buffer TX/RX I/O and control-frame helpers for handshakes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ringbuf::traits::{Consumer, Observer, Producer};

use crate::dsp::framing::FLAG_CTRL;
use crate::dsp::modem::{ModemDemodulator, ModemModulator};
use crate::dsp::ofdm::{analyze_vx2_sounder, Vx2LineProbeResult};
use crate::telemetry::SharedTelemetry;

use super::detectors::{analyze_v34_comb_block, finalize_vx1_probe, measure_vx1_comb_raw};
use super::Vx1LineProbeResult;

// ============================================================================
// Interactive Two-Way Audio Handshake Runners (Caller & Answerer)
// ============================================================================

/// Helper struct providing non-overflowing TX/RX audio I/O during handshake phases.
pub(super) struct HandshakeIo<'a> {
    pub(super) tx: &'a mut ringbuf::HeapProd<f32>,
    pub(super) rx: &'a mut ringbuf::HeapCons<f32>,
    pub(super) rx_channel_idx: usize,
    pub(super) is_node_b: bool,
    /// When > 0 (acoustic mono modes), wait for TX playback + room echo tail before arming RX.
    pub(super) echo_blank_ms: u64,
    pub(super) telemetry: &'a SharedTelemetry,
    pub(super) stop: &'a Arc<AtomicBool>,
}

impl<'a> HandshakeIo<'a> {
    /// Transmit `samples` while continuously draining `rx` into the visualizer so buffers never stall.
    ///
    /// When `echo_blank_ms > 0` (real speaker + mic mono modes), waits until TX audio has drained
    /// from the output ring buffer plus the acoustic echo tail so local speaker echo never false-triggers RX.
    pub(super) fn tx_and_drain(&mut self, samples: &[f32]) -> bool {
        let mut idx = 0;
        let mut rx_chunk = [0.0f32; 256];
        while idx < samples.len() {
            if self.stop.load(Ordering::Relaxed) {
                return false;
            }
            let end = (idx + 240).min(samples.len());
            let pushed = self.tx.push_slice(&samples[idx..end]);
            idx += pushed;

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
                self.telemetry
                    .push_waveform(self.rx_channel_idx, &rx_chunk[..n]);
            }
            if pushed == 0 {
                thread::sleep(Duration::from_millis(3));
            }
        }

        if self.echo_blank_ms > 0 {
            // Wait for TX output ring buffer to drain so the speaker actually finished playing.
            let drain_deadline = Instant::now() + Duration::from_secs(3);
            while !self.tx.is_empty() && Instant::now() < drain_deadline {
                if self.stop.load(Ordering::Relaxed) {
                    return false;
                }
                let _ = self.read_rx_chunk(&mut rx_chunk);
                thread::sleep(Duration::from_millis(3));
            }
            // Discard remaining OS buffer + room reverberation tail.
            if !self.sleep_and_drain(self.echo_blank_ms) {
                return false;
            }
        }
        true
    }

    /// Wait for `ms` milliseconds while draining RX audio into the oscilloscope & FFT.
    pub(super) fn sleep_and_drain(&mut self, ms: u64) -> bool {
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
    pub(super) fn read_rx_chunk(&mut self, buf: &mut [f32]) -> usize {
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
    pub(super) fn wait_for_blocks<F>(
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
    pub(super) fn wait_for_v34_comb(&mut self, timeout: Duration) -> Result<f32, String> {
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

    /// Wait for the `V.X1-HS v1.0` 31-tone wideband comb and average up to 8 clean `960`-sample blocks.
    pub(super) fn wait_for_vx1_comb(&mut self, timeout: Duration) -> Result<Vx1LineProbeResult, String> {
        let deadline = Instant::now() + timeout;
        let mut accum = Vec::with_capacity(4096);
        let mut chunk = [0.0f32; 256];
        let mut stats = Vec::new();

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
            while accum.len() >= 960 {
                if let Some(st) = measure_vx1_comb_raw(&accum[..960]) {
                    stats.push(st);
                    if stats.len() >= 8 {
                        return Ok(finalize_vx1_probe(&stats));
                    }
                } else if stats.len() >= 3 {
                    return Ok(finalize_vx1_probe(&stats));
                }
                accum.drain(0..960);
            }
        }
        if stats.len() >= 2 {
            return Ok(finalize_vx1_probe(&stats));
        }
        Err("Timed out waiting for V.X1 wideband comb probe".to_string())
    }

    /// Wait for the `V.X2-HS v2.0` 8-symbol repeated 228-tone OFDM wideband channel sounder.
    pub(super) fn wait_for_vx2_sounder(&mut self, timeout: Duration) -> Result<Vx2LineProbeResult, String> {
        let deadline = Instant::now() + timeout;
        let mut accum = Vec::with_capacity(12_000);
        let mut chunk = [0.0f32; 256];
        let mut since_check = 0usize;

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
            since_check += n;
            // Once enough audio for the ~100 ms sounder is buffered, scan every ~20 ms.
            if accum.len() >= 5_600 && since_check >= 1_024 {
                since_check = 0;
                if let Some(res) = analyze_vx2_sounder(&accum) {
                    return Ok(res);
                }
                // Keep a rolling 180 ms window so earlier chirp audio slides out cleanly.
                if accum.len() > 9_000 {
                    let drop_n = accum.len() - 7_200;
                    accum.drain(0..drop_n);
                }
            }
        }
        Err("Timed out waiting for V.X2 OFDM wideband sounder".to_string())
    }

    /// Receive a valid `FLAG_CTRL` handshake frame using the provided live demodulator.
    pub(super) fn recv_ctrl_frame(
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
                    // In echo-blanked mono mode, pause briefly before replying so the sender's
                    // post-TX echo blanking window has finished and its RX is open.
                    if self.echo_blank_ms > 0 {
                        let _ = self.sleep_and_drain(self.echo_blank_ms);
                    }
                    return Ok(msg);
                }
            }
        }
        Err("Timed out waiting for control frame".to_string())
    }

    /// Send a real `FLAG_CTRL` frame using the given modulator (plus short trailing guard silence).
    pub(super) fn send_ctrl_frame(&mut self, modulator: &mut dyn ModemModulator, text: &str) -> bool {
        let payload = text.as_bytes();
        self.telemetry
            .update_node(self.is_node_b, |node| node.record_tx(payload.len()));
        let mut pcm = modulator.modulate_frame(FLAG_CTRL, payload);
        pcm.extend(std::iter::repeat_n(0.0f32, 360));
        self.tx_and_drain(&pcm)
    }
}
