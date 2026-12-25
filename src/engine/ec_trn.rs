//! Alternating silent Acoustic Echo Canceller training (`EC-TRN`) executed before `ONLINE`
//! in [`crate::config::DuplexMode::AecFullDuplexMono`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ringbuf::traits::{Consumer, Observer, Producer};

use crate::config::NodeRole;
use crate::dsp::aec::{gen_aec_training_prbs, AecControl};
use crate::telemetry::SharedTelemetry;

/// Alternating silent Acoustic Echo Canceller training (`EC-TRN`) executed right before
/// `ONLINE` in [`DuplexMode::AecFullDuplexMono`].
///
/// - **Slot 1 (Caller trains, Answerer silent)**: Caller triggers `CMD_BEGIN_CAL`, sends a `420 ms`
///   flat-spectrum LFSR PRBS burst + `80 ms` tail, locks bulk delay + PBFDAF weights, and finishes.
/// - **Slot 2 (Answerer trains, Caller silent)**: Exact symmetric mirror for Answerer.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_aec_ec_trn(
    role: NodeRole,
    is_node_b: bool,
    rx_channel_idx: usize,
    audio_tx: &mut ringbuf::HeapProd<f32>,
    audio_rx: &mut ringbuf::HeapCons<f32>,
    aec_ctrl: &Arc<AecControl>,
    telemetry: &SharedTelemetry,
    stop: &AtomicBool,
) -> bool {
    let drain_rx_for = |dur: Duration,
                        rx: &mut ringbuf::HeapCons<f32>,
                        tel: &SharedTelemetry,
                        stop_flag: &AtomicBool|
     -> bool {
        let deadline = Instant::now() + dur;
        let mut buf = [0.0f32; 256];
        while Instant::now() < deadline {
            if stop_flag.load(Ordering::Relaxed) {
                return false;
            }
            let mut n = 0;
            while n < buf.len() {
                if let Some(s) = rx.try_pop() {
                    buf[n] = s;
                    n += 1;
                } else {
                    break;
                }
            }
            if n > 0 {
                tel.push_waveform(rx_channel_idx, &buf[..n]);
            } else {
                thread::sleep(Duration::from_millis(3));
            }
        }
        true
    };

    let run_my_slot = |tx: &mut ringbuf::HeapProd<f32>,
                       rx: &mut ringbuf::HeapCons<f32>|
     -> bool {
        telemetry.set_handshake_stage(format!("AEC EC-TRN ({})", role.label()));
        if !drain_rx_for(Duration::from_millis(30), rx, telemetry, stop) {
            return false;
        }
        aec_ctrl.request_begin_calibration();
        // Give the audio callback ~20 ms to apply CMD_BEGIN_CAL & trim ref ring before PRBS starts.
        if !drain_rx_for(Duration::from_millis(20), rx, telemetry, stop) {
            return false;
        }

        let mut prbs = gen_aec_training_prbs(0.68);
        prbs.extend(std::iter::repeat_n(0.0f32, 4_800)); // 100 ms trailing silence for reverb tail
        let mut idx = 0;
        let mut rx_buf = [0.0f32; 256];
        while idx < prbs.len() {
            if stop.load(Ordering::Relaxed) {
                return false;
            }
            let pushed = tx.push_slice(&prbs[idx..]);
            idx += pushed;
            let mut n = 0;
            while n < rx_buf.len() {
                if let Some(s) = rx.try_pop() {
                    rx_buf[n] = s;
                    n += 1;
                } else {
                    break;
                }
            }
            if n > 0 {
                telemetry.push_waveform(rx_channel_idx, &rx_buf[..n]);
            } else if pushed == 0 {
                thread::sleep(Duration::from_millis(3));
            }
        }

        // Wait until TX ring fully drains through DAC/VirtualWire, plus 90 ms acoustic propagation tail.
        let drain_deadline = Instant::now() + Duration::from_millis(1400);
        while tx.occupied_len() > 0 && Instant::now() < drain_deadline {
            if !drain_rx_for(Duration::from_millis(10), rx, telemetry, stop) {
                return false;
            }
        }
        if !drain_rx_for(Duration::from_millis(90), rx, telemetry, stop) {
            return false;
        }

        aec_ctrl.request_finish_training();
        if !drain_rx_for(Duration::from_millis(35), rx, telemetry, stop) {
            return false;
        }

        let erle = aec_ctrl.erle_db();
        let delay = aec_ctrl.delay_ms();
        let cal = aec_ctrl.is_calibrated();
        let ir = aec_ctrl.ir_preview();
        telemetry.update_node(is_node_b, |n| {
            n.aec_erle_db = erle;
            n.aec_delay_ms = delay;
            if !ir.is_empty() {
                n.aec_ir_preview = ir;
            }
        });
        telemetry.push_log(format!(
            "{}: AEC EC-TRN {} (delay={:.1}ms, ERLE={:.1}dB)",
            role.label(),
            if cal { "locked" } else { "bypassed (no echo)" },
            delay,
            erle
        ));
        true
    };

    // Energy-gated turn-around wait: listens for peer's EC-TRN PRBS burst to start AND finish
    // cleanly (130 ms post-burst silence) so Caller & Answerer never collide regardless of OS latency!
    let wait_peer_slot = |rx: &mut ringbuf::HeapCons<f32>| -> bool {
        let start = Instant::now();
        let start_timeout = Duration::from_millis(950);
        let hard_timeout = Duration::from_millis(1900);
        let mut seen_burst = false;
        let mut active_blocks = 0u32;
        let mut quiet_blocks = 0u32;
        let mut buf = [0.0f32; 256];
        let mut filled = 0usize;

        while start.elapsed() < hard_timeout {
            if stop.load(Ordering::Relaxed) {
                return false;
            }
            while filled < buf.len() {
                if let Some(s) = rx.try_pop() {
                    buf[filled] = s;
                    filled += 1;
                } else {
                    break;
                }
            }
            if filled < buf.len() {
                if !seen_burst && start.elapsed() > start_timeout {
                    break;
                }
                thread::sleep(Duration::from_millis(3));
                continue;
            }

            telemetry.push_waveform(rx_channel_idx, &buf);
            let rms = (buf.iter().map(|s| s * s).sum::<f32>() / buf.len() as f32).sqrt();
            filled = 0;

            if !seen_burst {
                if rms > 0.020 {
                    active_blocks += 1;
                    if active_blocks >= 4 {
                        seen_burst = true;
                        quiet_blocks = 0;
                    }
                } else {
                    active_blocks = 0;
                    if start.elapsed() > start_timeout {
                        break;
                    }
                }
            } else if rms < 0.012 {
                quiet_blocks += 1;
                // 26 blocks * 256 / 48000 = 138 ms of clean silence after peer PRBS + reverb tail.
                if quiet_blocks >= 26 {
                    break;
                }
            } else {
                quiet_blocks = 0;
            }
        }
        true
    };

    match role {
        NodeRole::Caller => {
            if !run_my_slot(audio_tx, audio_rx) {
                return false;
            }
            telemetry.set_handshake_stage("AEC EC-TRN (Answerer)");
            wait_peer_slot(audio_rx)
        }
        NodeRole::Answerer => {
            telemetry.set_handshake_stage("AEC EC-TRN (Caller)");
            if !wait_peer_slot(audio_rx) {
                return false;
            }
            run_my_slot(audio_tx, audio_rx)
        }
    }
}
