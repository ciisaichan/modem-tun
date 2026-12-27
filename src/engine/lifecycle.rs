//! Per-node lifecycle orchestration: live two-way handshake, alternating AEC `EC-TRN`,
//! `utun` packet reader, and online TX/RX worker thread startup.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TrySendError};
use ringbuf::traits::Consumer;

use crate::audio::LiveAudioParams;
use crate::config::{DuplexMode, HandshakeStyle, ModemPreset, NodeRole, Vx1Tier, Vx2Profile};
use crate::dsp::aec::AecControl;
use crate::dsp::handshake::{
    run_answerer_handshake, run_caller_handshake_with_dial_opts, DialOptions,
};
use crate::dsp::modem::build_tx_rx_modems_for_session;
use crate::dsp::ofdm::SraController;
use crate::dsp::v42::V42Link;
use crate::net::nat::LoopbackNatRule;
use crate::net::utun::UtunDevice;
use crate::telemetry::{LinkState, SharedTelemetry};

use super::ec_trn::run_aec_ec_trn;
use super::rx_worker::spawn_rx_data_worker;
use super::tx_worker::run_tx_data_loop;
use super::{LinkOptions, TxPacket};

/// Runs the complete node lifecycle: live over-audio handshake -> seamless transition to TX/RX data workers.
#[allow(clippy::too_many_arguments, dead_code)]
pub(super) fn spawn_node_lifecycle(
    thread_name: &'static str,
    is_node_b: bool,
    role: NodeRole,
    rx_channel_idx: usize,
    direction_label: &'static str,
    preset: ModemPreset,
    duplex: DuplexMode,
    handshake_style: HandshakeStyle,
    is_loopback: bool,
    audio_tx: ringbuf::HeapProd<f32>,
    audio_rx: ringbuf::HeapCons<f32>,
    aec_ctrl: Option<Arc<AecControl>>,
    rx_packets: Receiver<TxPacket>,
    utun: Option<Arc<UtunDevice>>,
    nat_rule: Option<LoopbackNatRule>,
    ready_count: Arc<AtomicUsize>,
    expected_ready: usize,
    failed_flag: Arc<AtomicBool>,
    audio_params: LiveAudioParams,
    telemetry: SharedTelemetry,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    spawn_node_lifecycle_with_options(
        thread_name,
        is_node_b,
        role,
        rx_channel_idx,
        direction_label,
        preset,
        duplex,
        handshake_style,
        is_loopback,
        audio_tx,
        audio_rx,
        aec_ctrl,
        rx_packets,
        utun,
        nat_rule,
        ready_count,
        expected_ready,
        failed_flag,
        audio_params,
        telemetry,
        stop,
        LinkOptions::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_node_lifecycle_with_options(
    thread_name: &'static str,
    is_node_b: bool,
    role: NodeRole,
    rx_channel_idx: usize,
    direction_label: &'static str,
    preset: ModemPreset,
    duplex: DuplexMode,
    handshake_style: HandshakeStyle,
    is_loopback: bool,
    mut audio_tx: ringbuf::HeapProd<f32>,
    mut audio_rx: ringbuf::HeapCons<f32>,
    aec_ctrl: Option<Arc<AecControl>>,
    rx_packets: Receiver<TxPacket>,
    utun: Option<Arc<UtunDevice>>,
    nat_rule: Option<LoopbackNatRule>,
    ready_count: Arc<AtomicUsize>,
    expected_ready: usize,
    failed_flag: Arc<AtomicBool>,
    audio_params: LiveAudioParams,
    telemetry: SharedTelemetry,
    stop: Arc<AtomicBool>,
    options: LinkOptions,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            // 1. Live Two-Way Acoustic Handshake Phase.
            let mut negotiated_vx1_tier: Option<Vx1Tier> = if preset == ModemPreset::Vx1HyperBand {
                Some(Vx1Tier::T4Turbo80k)
            } else {
                None
            };
            let mut negotiated_vx2_profile: Option<Vx2Profile> =
                if preset == ModemPreset::Vx2HyperOfdm {
                    Some(Vx2Profile::turbo_48k_1024qam())
                } else {
                    None
                };
            // In mono handshake turns (before AEC EC-TRN locks), blank local echo tail during turns.
            let hs_echo_blank_ms = if matches!(
                duplex,
                DuplexMode::HalfDuplexMono | DuplexMode::AecFullDuplexMono
            ) {
                audio_params.get_echo_blank_ms() as u64
            } else if duplex == DuplexMode::FddMono {
                if is_loopback {
                    60
                } else {
                    180
                }
            } else {
                0
            };

            let needs_ec_trn = duplex == DuplexMode::AecFullDuplexMono && aec_ctrl.is_some();

            if handshake_style != HandshakeStyle::Off {
                let wait_timeout = if is_loopback {
                    Duration::from_secs(options.carrier_wait_secs.clamp(3, 6) as u64)
                } else {
                    Duration::from_secs(options.carrier_wait_secs.clamp(3, 90) as u64)
                };
                let hs_res = match role {
                    NodeRole::Caller => run_caller_handshake_with_dial_opts(
                        preset,
                        handshake_style,
                        &options.dial_number,
                        options.dtmf_duration_ms,
                        DialOptions {
                            region: options.region,
                            pulse_dial: options.pulse_dial,
                            s8_pause_secs: options.s8_pause_secs,
                        },
                        hs_echo_blank_ms,
                        &mut audio_tx,
                        &mut audio_rx,
                        rx_channel_idx,
                        &telemetry,
                        &stop,
                        wait_timeout,
                    ),
                    NodeRole::Answerer => run_answerer_handshake(
                        preset,
                        handshake_style,
                        hs_echo_blank_ms,
                        &mut audio_tx,
                        &mut audio_rx,
                        rx_channel_idx,
                        is_node_b,
                        &telemetry,
                        &stop,
                        wait_timeout,
                    ),
                };

                match hs_res {
                    Ok(outcome) => {
                        if let Some(tier) = outcome.negotiated_vx1_tier {
                            negotiated_vx1_tier = Some(tier);
                            telemetry.set_negotiated_vx1_tier(Some(tier));
                        }
                        if let Some(prof) = outcome.negotiated_vx2_profile {
                            negotiated_vx2_profile = Some(prof);
                            telemetry.set_negotiated_vx2_profile(Some(prof));
                        }
                        // Flush any packets queued before Online, BEFORE signaling readiness.
                        while rx_packets.try_recv().is_ok() {}
                        while audio_rx.try_pop().is_some() {}
                        ready_count.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(reason) => {
                        if !stop.load(Ordering::Relaxed) {
                            failed_flag.store(true, Ordering::SeqCst);
                            telemetry.set_link_state(LinkState::NoCarrier);
                            telemetry.update_node(is_node_b, |n| {
                                n.err_led_until = Some(Instant::now() + Duration::from_secs(3));
                            });
                            telemetry.push_log(format!("NO CARRIER ({}): {}", role.label(), reason));
                        }
                        return;
                    }
                }

                // Wait for peer node in loopback mode so both finish handshake before EC-TRN / RX.
                let sync_deadline = Instant::now() + Duration::from_secs(3);
                while ready_count.load(Ordering::SeqCst) < expected_ready {
                    if stop.load(Ordering::Relaxed) || failed_flag.load(Ordering::Relaxed) {
                        return;
                    }
                    if Instant::now() > sync_deadline {
                        break;
                    }
                    while audio_rx.try_pop().is_some() {}
                    thread::sleep(Duration::from_millis(5));
                }
                while audio_rx.try_pop().is_some() {}
            } else {
                while rx_packets.try_recv().is_ok() {}
                while audio_rx.try_pop().is_some() {}
                if needs_ec_trn {
                    ready_count.fetch_add(1, Ordering::SeqCst);
                    let sync_deadline = Instant::now() + Duration::from_secs(2);
                    while ready_count.load(Ordering::SeqCst) < expected_ready {
                        if stop.load(Ordering::Relaxed) || failed_flag.load(Ordering::Relaxed) {
                            return;
                        }
                        if Instant::now() > sync_deadline {
                            break;
                        }
                        while audio_rx.try_pop().is_some() {}
                        thread::sleep(Duration::from_millis(2));
                    }
                }
            }

            // 1.5. Alternating Silent Acoustic Echo Canceller Training (`EC-TRN`) for 2-Wire Full-Duplex!
            if let Some(ref ctrl) = aec_ctrl {
                if duplex == DuplexMode::AecFullDuplexMono {
                    if !run_aec_ec_trn(
                        role,
                        is_node_b,
                        rx_channel_idx,
                        &mut audio_tx,
                        &mut audio_rx,
                        ctrl,
                        &telemetry,
                        &stop,
                    ) {
                        return;
                    }
                    while rx_packets.try_recv().is_ok() {}
                    while audio_rx.try_pop().is_some() {}
                }
            }

            // 2. Online Data Phase: hand audio_rx to a dedicated RX thread, run TX loop on this thread.
            let half_duplex = duplex == DuplexMode::HalfDuplexMono;
            let session_epoch = Instant::now();
            let tx_blanking = Arc::new(AtomicBool::new(false));
            let rx_carrier_active = Arc::new(AtomicBool::new(false));
            let last_rx_activity_ms = Arc::new(AtomicU64::new(0));

            let effective_bps = if let Some(p) = negotiated_vx2_profile {
                p.net_bitrate_bps()
            } else if let Some(t) = negotiated_vx1_tier {
                t.bitrate_bps()
            } else {
                preset.bitrate_bps()
            };
            let v42_link = if options.v42_enabled {
                Some(Arc::new(Mutex::new(V42Link::new(
                    effective_bps,
                    options.mtu,
                    half_duplex,
                    audio_params.get_echo_blank_ms(),
                    options.v42bis_enabled,
                ))))
            } else {
                None
            };

            let pending_sra_to_peer: Arc<Mutex<Option<Vx2Profile>>> = Arc::new(Mutex::new(None));
            let pending_local_tx_profile: Arc<Mutex<Option<Vx2Profile>>> =
                Arc::new(Mutex::new(None));
            let sra_ctrl = if preset == ModemPreset::Vx2HyperOfdm && options.sra_enabled {
                let init_prof =
                    negotiated_vx2_profile.unwrap_or_else(Vx2Profile::turbo_48k_1024qam);
                telemetry.update_node(is_node_b, |n| {
                    n.tx_vx2_profile = Some(init_prof);
                    n.rx_vx2_profile = Some(init_prof);
                });
                Some(SraController::new(init_prof))
            } else {
                if let Some(p) = negotiated_vx2_profile {
                    telemetry.update_node(is_node_b, |n| {
                        n.tx_vx2_profile = Some(p);
                        n.rx_vx2_profile = Some(p);
                    });
                }
                None
            };

            let (modulator, demodulator) = build_tx_rx_modems_for_session(
                preset,
                role,
                negotiated_vx1_tier,
                negotiated_vx2_profile,
            );
            let rx_handle = spawn_rx_data_worker(
                &format!("{}-rx", thread_name),
                is_node_b,
                is_loopback,
                half_duplex,
                options.carrier_loss_ds,
                rx_channel_idx,
                direction_label,
                demodulator,
                audio_rx,
                utun,
                nat_rule,
                session_epoch,
                tx_blanking.clone(),
                rx_carrier_active.clone(),
                last_rx_activity_ms.clone(),
                v42_link.clone(),
                sra_ctrl,
                pending_sra_to_peer.clone(),
                pending_local_tx_profile.clone(),
                aec_ctrl.clone(),
                audio_params.clone(),
                telemetry.clone(),
                stop.clone(),
            );

            // Only publish `LinkState::Online` once every node's RX worker is live and stale buffers are flushed.
            if handshake_style != HandshakeStyle::Off || needs_ec_trn {
                let live = ready_count.fetch_add(1, Ordering::SeqCst) + 1;
                if live >= expected_ready * 2 && !failed_flag.load(Ordering::Relaxed) {
                    telemetry.clear_constellations();
                    telemetry.set_link_state(LinkState::Online);
                    let mode_desc = if let Some(p) = negotiated_vx2_profile {
                        format!(
                            "V.X2 HyperOFDM [{} | net {} / raw {} bps]",
                            p.label(),
                            p.net_bitrate_bps(),
                            p.raw_bitrate_bps()
                        )
                    } else if let Some(t) = negotiated_vx1_tier {
                        format!("V.X1 HyperBand [{}]", t.label())
                    } else {
                        preset.label().to_string()
                    };
                    let v42_tag = if options.v42_enabled && options.v42bis_enabled {
                        " | V.42 LAPM + V.42bis"
                    } else if options.v42_enabled {
                        " | V.42 LAPM"
                    } else {
                        ""
                    };
                    let aec_tag = if needs_ec_trn { " | AEC 2-Wire FDX" } else { "" };
                    telemetry.push_log(format!(
                        "CARRIER LOCKED - Link ONLINE ({}{}{})",
                        mode_desc, v42_tag, aec_tag
                    ));
                }
            }

            run_tx_data_loop(
                is_node_b,
                role,
                is_loopback,
                half_duplex,
                options.carrier_loss_ds,
                session_epoch,
                modulator,
                rx_packets,
                audio_tx,
                tx_blanking,
                rx_carrier_active,
                last_rx_activity_ms,
                v42_link,
                pending_sra_to_peer,
                pending_local_tx_profile,
                options.hangup_disc_requested,
                options.disc_sent_ack,
                audio_params,
                telemetry,
                stop,
            );

            let _ = rx_handle.join();
        })
        .expect("Failed to spawn node lifecycle thread")
}

pub(super) fn spawn_utun_reader(
    thread_name: &str,
    is_node_b: bool,
    utun: Arc<UtunDevice>,
    tx_queue: Sender<TxPacket>,
    filter_multicast: Arc<AtomicBool>,
    telemetry: SharedTelemetry,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    let expected_peer = utun.peer_ip();
    thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match utun.read_packet(50) {
                    Ok(Some((flags, payload))) => {
                        if filter_multicast.load(Ordering::Relaxed)
                            && UtunDevice::should_filter_noise(flags, &payload, expected_peer)
                        {
                            continue;
                        }
                        if payload.len() > crate::dsp::MAX_FRAME_PAYLOAD {
                            continue;
                        }
                        match tx_queue.try_send(TxPacket { flags, payload }) {
                            Ok(()) => {
                                let depth = tx_queue.len();
                                telemetry.update_node(is_node_b, |n| n.tx_queue_depth = depth);
                            }
                            Err(TrySendError::Full(_)) => {
                                telemetry.update_node(is_node_b, |n| n.tx_drops += 1);
                            }
                            Err(TrySendError::Disconnected(_)) => break,
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        telemetry.push_log(format!("utun read error on {}: {}", utun.name(), e));
                        thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        })
        .expect("Failed to spawn utun reader thread")
}
