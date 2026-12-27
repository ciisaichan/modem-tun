//! Online TX data worker: V.X2 SRA profile application, V.42 LAPM ARQ scheduling,
//! half-duplex CSMA/echo-blanking gating, and blocking ring-buffer sample output.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use ringbuf::traits::{Observer, Producer};

use crate::audio::LiveAudioParams;
use crate::config::{NodeRole, Vx2Profile};
use crate::dsp::framing::FLAG_CTRL;
use crate::dsp::modem::ModemModulator;
use crate::dsp::v42::{build_disc_frame, build_keepalive_frame, V42Link, V42_I_HDR_LEN};
use crate::dsp::SAMPLE_RATE;
use crate::telemetry::SharedTelemetry;

use super::TxPacket;

/// Full-duplex TX audio ring low-water pacing target (`~66.7 ms` at `48 kHz`): keeps audio
/// callbacks continuously fed with zero silence underruns while preventing multi-second TX
/// ring-buffer bloat so V.42 `T401` timers, `RR`/`REJ` ACKs, SRA updates, and TCP RTT stay crisp.
const TX_PACING_LOW_WATER_SAMPLES: usize = 3_200;

/// Idle interval before transmitting a V.42 `T403` keepalive supervisory frame in full-duplex Node mode.
const V42_T403_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(3_500);

#[allow(clippy::too_many_arguments)]
pub(super) fn run_tx_data_loop(
    is_node_b: bool,
    role: NodeRole,
    is_loopback: bool,
    half_duplex: bool,
    carrier_loss_ds: u8,
    session_epoch: Instant,
    mut modulator: Box<dyn ModemModulator>,
    rx_packets: Receiver<TxPacket>,
    mut audio_tx: ringbuf::HeapProd<f32>,
    tx_blanking: Arc<AtomicBool>,
    rx_carrier_active: Arc<AtomicBool>,
    last_rx_activity_ms: Arc<AtomicU64>,
    v42_link: Option<Arc<Mutex<V42Link>>>,
    pending_sra_to_peer: Arc<Mutex<Option<Vx2Profile>>>,
    pending_local_tx_profile: Arc<Mutex<Option<Vx2Profile>>>,
    hangup_disc_requested: Option<Arc<AtomicBool>>,
    disc_sent_ack: Option<Arc<AtomicBool>>,
    audio_params: LiveAudioParams,
    telemetry: SharedTelemetry,
    stop: Arc<AtomicBool>,
) {
    let gap = vec![0.0f32; 480];
    let mut last_tx_end: Option<Instant> = None;
    let mut last_reported_depth: usize = usize::MAX;
    let mut last_tx_activity = Instant::now();
    let mut last_xrun_sync = Instant::now();
    let mut last_synced_xruns = (0u64, 0u64);
    let keepalive_enabled =
        !is_loopback && !half_duplex && carrier_loss_ds > 0 && v42_link.is_some();

    // Helper: transmit one framed payload over audio with Half-Duplex CSMA/echo-blanking protection.
    // When `v42_seq` is present, stamps exact physical wire-completion onto `V42Link` both before
    // and after `push_samples_blocking` so `T401` strictly starts after audio finishes playing.
    let transmit_wire = |flags: u8,
                         payload: &[u8],
                         v42_seq: Option<u8>,
                         modulator: &mut Box<dyn ModemModulator>,
                         audio_tx: &mut ringbuf::HeapProd<f32>,
                         last_tx_end: &mut Option<Instant>| {
        if half_duplex {
            let echo_blank_ms = audio_params.get_echo_blank_ms() as u64;
            let rx_turnaround_ms = echo_blank_ms + 45;
            const POST_TX_YIELD_MS: u64 = 190;
            const IDLE_ANSWERER_STAGGER_MS: u64 = 60;

            let gate_start = Instant::now();
            let gate_deadline = gate_start + Duration::from_secs(6);
            let mut idle_stagger_done = role != NodeRole::Answerer;

            while Instant::now() < gate_deadline && !stop.load(Ordering::Relaxed) {
                if rx_carrier_active.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }

                let now_ms = session_epoch.elapsed().as_millis() as u64;
                let last_rx_ms = last_rx_activity_ms.load(Ordering::Acquire);
                if last_rx_ms > 0 && now_ms.saturating_sub(last_rx_ms) < rx_turnaround_ms {
                    idle_stagger_done = true;
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }

                if let Some(tx_end) = *last_tx_end {
                    if tx_end.elapsed() < Duration::from_millis(POST_TX_YIELD_MS) {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                }

                if !idle_stagger_done {
                    if gate_start.elapsed() < Duration::from_millis(IDLE_ANSWERER_STAGGER_MS) {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    idle_stagger_done = true;
                    continue;
                }

                break;
            }
            tx_blanking.store(true, Ordering::SeqCst);
        }

        let samples = modulator.modulate_frame(flags, payload);
        if let (Some(seq), Some(ref v42_arc)) = (v42_seq, &v42_link) {
            let queued_before = audio_tx.occupied_len();
            let est_secs = (queued_before + samples.len() + gap.len()) as f64 / SAMPLE_RATE as f64;
            let est_done = Instant::now() + Duration::from_secs_f64(est_secs);
            if let Ok(mut g) = v42_arc.lock() {
                g.mark_frame_transmitted(seq, est_done);
            }
        }

        push_samples_blocking(audio_tx, &samples, &stop);
        push_samples_blocking(audio_tx, &gap, &stop);

        if half_duplex {
            let drain_deadline = Instant::now() + Duration::from_secs(4);
            while !audio_tx.is_empty()
                && Instant::now() < drain_deadline
                && !stop.load(Ordering::Relaxed)
            {
                thread::sleep(Duration::from_millis(4));
            }
            let tail_ms = audio_params.get_echo_blank_ms() as u64;
            let tail_deadline = Instant::now() + Duration::from_millis(tail_ms);
            while Instant::now() < tail_deadline && !stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(4));
            }
            tx_blanking.store(false, Ordering::SeqCst);
            *last_tx_end = Some(Instant::now());
        }

        if let (Some(seq), Some(ref v42_arc)) = (v42_seq, &v42_link) {
            let wire_done = if half_duplex {
                Instant::now()
            } else {
                let rem_samples = audio_tx.occupied_len();
                Instant::now()
                    + Duration::from_secs_f64(rem_samples as f64 / SAMPLE_RATE as f64)
            };
            if let Ok(mut g) = v42_arc.lock() {
                g.mark_frame_transmitted(seq, wire_done);
            }
        }
    };

    while !stop.load(Ordering::Relaxed) {
        // Periodically sync live audio XRUN counters into shared telemetry.
        if last_xrun_sync.elapsed() >= Duration::from_millis(250) {
            last_xrun_sync = Instant::now();
            let cur_xruns = (
                audio_params.get_tx_underruns(),
                audio_params.get_rx_overruns(),
            );
            if cur_xruns != last_synced_xruns {
                last_synced_xruns = cur_xruns;
                telemetry.set_audio_xruns(cur_xruns.0, cur_xruns.1);
            }
        }

        // Graceful V.42 `DISC` hangup burst before tearing down audio streams.
        if let Some(ref disc_req) = hangup_disc_requested {
            if disc_req.load(Ordering::Acquire) {
                if v42_link.is_some() {
                    let (disc_flags, disc_payload) = build_disc_frame();
                    let disc_samples = modulator.modulate_frame(disc_flags, &disc_payload);
                    let flush_gap = vec![0.0f32; 960];
                    push_samples_blocking(&mut audio_tx, &disc_samples, &stop);
                    push_samples_blocking(&mut audio_tx, &flush_gap, &stop);
                    let drain_deadline = Instant::now() + Duration::from_millis(140);
                    while !audio_tx.is_empty()
                        && Instant::now() < drain_deadline
                        && !stop.load(Ordering::Relaxed)
                    {
                        thread::sleep(Duration::from_millis(4));
                    }
                    // Allow one final audio/UDP playout block to flush onto the wire.
                    thread::sleep(Duration::from_millis(15));
                }
                if let Some(ref ack) = disc_sent_ack {
                    ack.store(true, Ordering::Release);
                }
                break;
            }
        }

        // Low-water TX audio pacing in full-duplex: wait until <67 ms remains in the DAC ring
        // before pulling/modulating the next frame so wire utilization stays 100% while TX queue
        // bloat stays minimal (allows prompt V.42 ACKs/REJs and SRA control injection).
        if !half_duplex {
            while audio_tx.occupied_len() > TX_PACING_LOW_WATER_SAMPLES
                && !stop.load(Ordering::Relaxed)
                && !hangup_disc_requested
                    .as_ref()
                    .is_some_and(|f| f.load(Ordering::Acquire))
            {
                thread::sleep(Duration::from_millis(3));
            }
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if hangup_disc_requested
                .as_ref()
                .is_some_and(|f| f.load(Ordering::Acquire))
            {
                continue;
            }
        }

        // Apply any hitless V.X2 SRA TX profile update received from the peer immediately!
        if let Some(new_prof) = pending_local_tx_profile
            .lock()
            .ok()
            .and_then(|mut g| g.take())
        {
            modulator.set_vx2_profile(new_prof);
            telemetry.update_node(is_node_b, |n| {
                n.tx_vx2_profile = Some(new_prof);
                n.sra_switches += 1;
            });
            if !is_node_b {
                telemetry.set_negotiated_vx2_profile(Some(new_prof));
            }
            telemetry.push_log(format!(
                "SRA ({}): TX adapted -> {} ({})",
                role.label(),
                new_prof.label(),
                new_prof.encode_compact()
            ));
        }

        // High-priority robust QPSK `FLAG_CTRL` SRA feedback frame to tell the peer to adapt TX!
        if let Some(req_prof) = pending_sra_to_peer.lock().ok().and_then(|mut g| g.take()) {
            let msg = format!("SRA:{}", req_prof.encode_compact());
            telemetry.update_node(is_node_b, |n| {
                n.tx_led_until = Some(Instant::now() + Duration::from_millis(180));
            });
            transmit_wire(
                FLAG_CTRL,
                msg.as_bytes(),
                None,
                &mut modulator,
                &mut audio_tx,
                &mut last_tx_end,
            );
            last_tx_activity = Instant::now();
            continue;
        }

        if let Some(ref v42_arc) = v42_link {
            let now = Instant::now();

            // Priority 1: V.42 LAPM fast-retransmit (`REJ`) or `T401` timeout retransmission.
            let retx = v42_arc.lock().ok().and_then(|mut g| g.poll_retransmit(now));
            if let Some(wf) = retx {
                telemetry.update_node(is_node_b, |n| n.record_v42_retransmit());
                transmit_wire(
                    wf.flags,
                    &wf.payload,
                    wf.seq,
                    &mut modulator,
                    &mut audio_tx,
                    &mut last_tx_end,
                );
                last_tx_activity = Instant::now();
                continue;
            }

            // Priority 2: Dequeue a new packet when sliding window has space.
            let can_send = v42_arc.lock().map(|g| g.can_send_new()).unwrap_or(true);
            let next_pkt = if can_send {
                rx_packets.try_recv().ok()
            } else {
                None
            };
            if let Some(pkt) = next_pkt {
                let wf = v42_arc
                    .lock()
                    .unwrap()
                    .enqueue_new_i_frame(pkt.flags, &pkt.payload, now);
                let depth = rx_packets.len();
                last_reported_depth = depth;
                let wire_body_len = wf.payload.len().saturating_sub(V42_I_HDR_LEN);
                telemetry.update_node(is_node_b, |n| {
                    n.tx_queue_depth = depth;
                    n.record_tx(wf.raw_len);
                    n.record_v42_comp_stats(wf.raw_len, wire_body_len, wf.compressed);
                });
                transmit_wire(
                    wf.flags,
                    &wf.payload,
                    wf.seq,
                    &mut modulator,
                    &mut audio_tx,
                    &mut last_tx_end,
                );
                last_tx_activity = Instant::now();
                continue;
            }

            // Priority 3: Standalone V.42 Supervisory `REJ` / `RR` ACK frame.
            let sup = v42_arc.lock().ok().and_then(|mut g| g.poll_supervisory(now));
            if let Some(wf) = sup {
                telemetry.update_node(is_node_b, |n| {
                    n.tx_led_until = Some(Instant::now() + Duration::from_millis(160));
                });
                transmit_wire(
                    wf.flags,
                    &wf.payload,
                    None,
                    &mut modulator,
                    &mut audio_tx,
                    &mut last_tx_end,
                );
                last_tx_activity = Instant::now();
                continue;
            }

            // Priority 4: V.42 `T403` idle keepalive probe in non-loopback full-duplex Node mode.
            if keepalive_enabled && last_tx_activity.elapsed() >= V42_T403_KEEPALIVE_INTERVAL {
                let (quiescent, nr) = v42_arc
                    .lock()
                    .map(|g| (g.is_quiescent(), g.rx_expected_nr()))
                    .unwrap_or((false, 0));
                if quiescent {
                    let (ka_flags, ka_payload) = build_keepalive_frame(nr);
                    transmit_wire(
                        ka_flags,
                        &ka_payload,
                        None,
                        &mut modulator,
                        &mut audio_tx,
                        &mut last_tx_end,
                    );
                    last_tx_activity = Instant::now();
                    continue;
                }
            }

            // Idle wait: sleep briefly or wake immediately when a new outbound packet arrives.
            if can_send {
                let wait_dur = if v42_arc.lock().map(|g| g.is_quiescent()).unwrap_or(true) {
                    Duration::from_millis(20)
                } else {
                    Duration::from_millis(10)
                };
                if let Ok(pkt) = rx_packets.recv_timeout(wait_dur) {
                    let wf = v42_arc.lock().unwrap().enqueue_new_i_frame(
                        pkt.flags,
                        &pkt.payload,
                        Instant::now(),
                    );
                    let depth = rx_packets.len();
                    last_reported_depth = depth;
                    let wire_body_len = wf.payload.len().saturating_sub(V42_I_HDR_LEN);
                    telemetry.update_node(is_node_b, |n| {
                        n.tx_queue_depth = depth;
                        n.record_tx(wf.raw_len);
                        n.record_v42_comp_stats(wf.raw_len, wire_body_len, wf.compressed);
                    });
                    transmit_wire(
                        wf.flags,
                        &wf.payload,
                        wf.seq,
                        &mut modulator,
                        &mut audio_tx,
                        &mut last_tx_end,
                    );
                    last_tx_activity = Instant::now();
                } else {
                    let depth = rx_packets.len();
                    if depth != last_reported_depth {
                        last_reported_depth = depth;
                        telemetry.update_node(is_node_b, |n| n.tx_queue_depth = depth);
                    }
                }
            } else {
                let depth = rx_packets.len();
                if depth != last_reported_depth {
                    last_reported_depth = depth;
                    telemetry.update_node(is_node_b, |n| n.tx_queue_depth = depth);
                }
                thread::sleep(Duration::from_millis(10));
            }
        } else {
            // Direct unbuffered mode (`AT&Q0` / `--no-v42`): transmit raw frames identically to legacy mode.
            match rx_packets.recv_timeout(Duration::from_millis(40)) {
                Ok(pkt) => {
                    let depth = rx_packets.len();
                    last_reported_depth = depth;
                    telemetry.update_node(is_node_b, |n| {
                        n.tx_queue_depth = depth;
                        n.record_tx(pkt.payload.len());
                    });
                    transmit_wire(
                        pkt.flags,
                        &pkt.payload,
                        None,
                        &mut modulator,
                        &mut audio_tx,
                        &mut last_tx_end,
                    );
                }
                Err(_) => {
                    if last_reported_depth != 0 {
                        last_reported_depth = 0;
                        telemetry.update_node(is_node_b, |n| n.tx_queue_depth = 0);
                    }
                }
            }
        }
    }
    tx_blanking.store(false, Ordering::SeqCst);
}

pub(super) fn push_samples_blocking(
    prod: &mut ringbuf::HeapProd<f32>,
    samples: &[f32],
    stop: &AtomicBool,
) {
    let mut idx = 0;
    while idx < samples.len() && !stop.load(Ordering::Relaxed) {
        let pushed = prod.push_slice(&samples[idx..]);
        idx += pushed;
        if idx < samples.len() {
            thread::sleep(Duration::from_millis(4));
        }
    }
}
