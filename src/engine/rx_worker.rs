//! Online RX data worker: streaming demodulation, half-duplex blanking, live AEC telemetry,
//! V.X2 Dynamic SRA feedback, V.42 LAPM frame reassembly, NAT rewriting, and `utun` writeback.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ringbuf::traits::Consumer;

use crate::audio::LiveAudioParams;
use crate::config::Vx2Profile;
use crate::dsp::aec::AecControl;
use crate::dsp::framing::{
    summarize_packet, FLAG_CTRL, FLAG_IPV4, FLAG_TEST, FLAG_V42_I, FLAG_V42_S,
};
use crate::dsp::modem::ModemDemodulator;
use crate::dsp::ofdm::SraController;
use crate::dsp::v42::V42Link;
use crate::net::nat::LoopbackNatRule;
use crate::net::utun::UtunDevice;
use crate::telemetry::{LinkState, SharedTelemetry};

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_rx_data_worker(
    thread_name: &str,
    is_node_b: bool,
    is_loopback: bool,
    half_duplex: bool,
    carrier_loss_ds: u8,
    channel_idx: usize,
    direction_label: &'static str,
    mut demod: Box<dyn ModemDemodulator>,
    mut audio_rx: ringbuf::HeapCons<f32>,
    utun: Option<Arc<UtunDevice>>,
    nat_rule: Option<LoopbackNatRule>,
    session_epoch: Instant,
    tx_blanking: Arc<AtomicBool>,
    rx_carrier_active: Arc<AtomicBool>,
    last_rx_activity_ms: Arc<AtomicU64>,
    v42_link: Option<Arc<Mutex<V42Link>>>,
    mut sra_ctrl: Option<SraController>,
    pending_sra_to_peer: Arc<Mutex<Option<Vx2Profile>>>,
    pending_local_tx_profile: Arc<Mutex<Option<Vx2Profile>>>,
    aec_ctrl: Option<Arc<AecControl>>,
    audio_params: LiveAudioParams,
    telemetry: SharedTelemetry,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            let mut chunk = vec![0.0f32; 1024];
            let zeros = [0.0f32; 1024];
            let mut last_aec_poll = Instant::now();
            let mut last_xrun_sync = Instant::now();
            let mut last_synced_xruns = (0u64, 0u64);
            let mut last_peer_activity = Instant::now();
            let carrier_loss_timeout =
                if !is_loopback && !half_duplex && v42_link.is_some() && carrier_loss_ds > 0 {
                    Some(Duration::from_millis(
                        ((carrier_loss_ds as u64) * 100).max(8_000),
                    ))
                } else {
                    None
                };
            let mut last_carrier_detect = false;
            let mut last_aec_erle = -1.0f32;
            let mut last_aec_delay = -1.0f32;

            while !stop.load(Ordering::Relaxed) {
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

                if let Some(timeout) = carrier_loss_timeout {
                    if last_peer_activity.elapsed() >= timeout {
                        telemetry.push_log(format!(
                            "Carrier lost (S10={}ds / {:.1}s silence) — NO CARRIER",
                            carrier_loss_ds,
                            timeout.as_secs_f32()
                        ));
                        telemetry.set_link_state(LinkState::NoCarrier);
                        stop.store(true, Ordering::SeqCst);
                        break;
                    }
                }
                if let Some(ref ctrl) = aec_ctrl {
                    if last_aec_poll.elapsed() >= Duration::from_millis(200) {
                        last_aec_poll = Instant::now();
                        let erle = ctrl.erle_db();
                        let delay = ctrl.delay_ms();
                        let ir = ctrl.ir_preview();
                        if (erle - last_aec_erle).abs() > 1e-3
                            || (delay - last_aec_delay).abs() > 1e-3
                            || !ir.is_empty()
                        {
                            last_aec_erle = erle;
                            last_aec_delay = delay;
                            telemetry.update_node(is_node_b, |n| {
                                n.aec_erle_db = erle;
                                n.aec_delay_ms = delay;
                                if !ir.is_empty() {
                                    n.aec_ir_preview = ir;
                                }
                            });
                        }
                    }
                }
                let count = audio_rx.pop_slice(&mut chunk);

                if count == 0 {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }

                let slice = &chunk[..count];
                telemetry.push_waveform(channel_idx, slice);

                // In Half-Duplex Mono acoustic mode, blank RX demodulator while local speaker is transmitting.
                let blanked = tx_blanking.load(Ordering::Acquire);
                let out = if blanked {
                    rx_carrier_active.store(false, Ordering::Release);
                    demod.process_samples(&zeros[..count])
                } else {
                    let o = demod.process_samples(slice);
                    rx_carrier_active.store(o.carrier_detect, Ordering::Release);
                    if o.carrier_detect || !o.frames.is_empty() {
                        let now_ms = session_epoch.elapsed().as_millis().max(1) as u64;
                        last_rx_activity_ms.store(now_ms, Ordering::Release);
                        last_peer_activity = Instant::now();
                    }
                    o
                };

                if out.carrier_detect != last_carrier_detect
                    || out.new_sync_locks > 0
                    || out.new_header_errors > 0
                    || !out.constellation_points.is_empty()
                    || out.channel_diag.is_some()
                {
                    last_carrier_detect = out.carrier_detect;
                    telemetry.update_node(is_node_b, |n| {
                        n.carrier_detect = out.carrier_detect;
                        n.sync_locks += out.new_sync_locks;
                        if out.new_header_errors > 0 {
                            for _ in 0..out.new_header_errors {
                                n.record_header_error();
                            }
                        }
                        if !out.constellation_points.is_empty() {
                            n.push_constellation(&out.constellation_points);
                        }
                        if let Some(ref diag) = out.channel_diag {
                            n.subband_snr_db = diag.subband_snr_db;
                            n.subband_atten_db = diag.subband_atten_db;
                            n.bin_snr_db = diag.bin_snr_db.clone();
                            n.rx_vx2_profile = Some(diag.rx_profile);
                        }
                    });
                }

                // Feed live per-frame V.X2 channel diagnostics into the SRA controller.
                if let (Some(ref diag), Some(ref mut sra)) = (&out.channel_diag, &mut sra_ctrl) {
                    if let Some(rec_prof) = sra.update(diag, Instant::now()) {
                        if let Ok(mut slot) = pending_sra_to_peer.lock() {
                            *slot = Some(rec_prof);
                        }
                    }
                    telemetry.update_node(is_node_b, |n| {
                        n.subband_snr_db = sra.ema_snr_db;
                        n.subband_atten_db = sra.ema_atten_db;
                    });
                }

                for mut frame in out.frames {
                    if frame.crc_ok {
                        // Intercept in-band SRA control frames (`FLAG_CTRL`: `"SRA:<compact>"`)!
                        if frame.flags == FLAG_CTRL {
                            let text = String::from_utf8_lossy(&frame.payload);
                            if let Some(compact) = text.trim().strip_prefix("SRA:") {
                                if let Some(new_prof) = Vx2Profile::decode_compact(compact) {
                                    if let Ok(mut slot) = pending_local_tx_profile.lock() {
                                        *slot = Some(new_prof);
                                    }
                                    telemetry.record_packet(
                                        direction_label,
                                        "SRA",
                                        format!("Adapt TX -> {}", new_prof.label()),
                                        frame.payload.len(),
                                        frame.airtime_ms,
                                        true,
                                    );
                                    continue;
                                }
                            }
                        }

                        if (frame.flags == FLAG_V42_I || frame.flags == FLAG_V42_S)
                            && v42_link.is_some()
                        {
                            let v42_arc = v42_link.as_ref().unwrap();
                            let outcome = v42_arc.lock().unwrap().on_rx_frame(
                                frame.flags,
                                &frame.payload,
                                Instant::now(),
                            );
                            if outcome.peer_disconnected {
                                telemetry.record_packet(
                                    direction_label,
                                    "V.42",
                                    "V.42 DISC (remote hangup)",
                                    frame.payload.len(),
                                    frame.airtime_ms,
                                    true,
                                );
                                telemetry.push_log("Remote peer disconnected (V.42 DISC)");
                                telemetry.set_link_state(LinkState::NoCarrier);
                                stop.store(true, Ordering::SeqCst);
                                return;
                            }
                            if outcome.peer_keepalive {
                                last_peer_activity = Instant::now();
                            }
                            if outcome.acked_frames > 0 {
                                telemetry.update_node(is_node_b, |n| {
                                    n.record_v42_ack(outcome.acked_frames);
                                });
                            }
                            if outcome.is_supervisory {
                                telemetry.update_node(is_node_b, |n| {
                                    n.rx_led_until = Some(Instant::now() + Duration::from_millis(140));
                                });
                                if let Some(ref s) = outcome.s_summary {
                                    if s.contains("REJ") {
                                        telemetry.record_packet(
                                            direction_label,
                                            "V.42",
                                            s.clone(),
                                            frame.payload.len(),
                                            frame.airtime_ms,
                                            true,
                                        );
                                    }
                                }
                                continue;
                            }

                            for mut pkt in outcome.delivered {
                                let (proto, mut summary) =
                                    summarize_packet(pkt.inner_flags, &pkt.payload);
                                if pkt.compressed {
                                    summary.push_str(&format!(
                                        " [V.42bis {}->{}B]",
                                        pkt.raw_len, pkt.wire_len
                                    ));
                                }
                                telemetry.update_node(is_node_b, |n| {
                                    n.record_rx_ok(pkt.raw_len);
                                    n.record_v42_comp_stats(
                                        pkt.raw_len,
                                        pkt.wire_len,
                                        pkt.compressed,
                                    );
                                });
                                telemetry.record_packet(
                                    direction_label,
                                    proto,
                                    summary,
                                    pkt.raw_len,
                                    frame.airtime_ms,
                                    true,
                                );

                                if pkt.inner_flags == FLAG_IPV4 {
                                    if let Some(ref rule) = nat_rule {
                                        rule.apply(&mut pkt.payload);
                                    }
                                }

                                if pkt.inner_flags != FLAG_TEST
                                    && pkt.inner_flags != crate::dsp::framing::FLAG_CTRL
                                {
                                    if let Some(ref dev) = utun {
                                        if let Err(e) =
                                            dev.write_packet(pkt.inner_flags, &pkt.payload)
                                        {
                                            telemetry.push_log(format!(
                                                "utun write error on {}: {}",
                                                dev.name(),
                                                e
                                            ));
                                        }
                                    }
                                }
                            }
                        } else {
                            // Unbuffered direct frame (`AT&Q0`).
                            let (proto, summary) = summarize_packet(frame.flags, &frame.payload);
                            telemetry
                                .update_node(is_node_b, |n| n.record_rx_ok(frame.payload.len()));
                            telemetry.record_packet(
                                direction_label,
                                proto,
                                summary,
                                frame.payload.len(),
                                frame.airtime_ms,
                                true,
                            );

                            if frame.flags == FLAG_IPV4 {
                                if let Some(ref rule) = nat_rule {
                                    rule.apply(&mut frame.payload);
                                }
                            }

                            if frame.flags != FLAG_TEST
                                && frame.flags != crate::dsp::framing::FLAG_CTRL
                            {
                                if let Some(ref dev) = utun {
                                    if let Err(e) = dev.write_packet(frame.flags, &frame.payload) {
                                        telemetry.push_log(format!(
                                            "utun write error on {}: {}",
                                            dev.name(),
                                            e
                                        ));
                                    }
                                }
                            }
                        }
                    } else {
                        telemetry.update_node(is_node_b, |n| n.record_crc_error());
                        if let Some(ref v42_arc) = v42_link {
                            if let Ok(mut g) = v42_arc.lock() {
                                g.on_rx_corrupt();
                            }
                        }
                        telemetry.record_packet(
                            direction_label,
                            "CRC-ERR",
                            if v42_link.is_some() {
                                format!(
                                    "Corrupted frame ({}B -> V.42 REJ requested)",
                                    frame.payload.len()
                                )
                            } else {
                                format!("Corrupted frame ({} bytes dropped)", frame.payload.len())
                            },
                            frame.payload.len(),
                            frame.airtime_ms,
                            false,
                        );
                    }
                }
            }
        })
        .expect("Failed to spawn RX worker")
}
