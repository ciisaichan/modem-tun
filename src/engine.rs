//! Modem runtime engine coordinating `utun` interfaces, CPFSK TX/RX workers, audio backends,
//! retro dial-up handshake playback, and live telemetry updates.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use ringbuf::traits::{Consumer, Producer};

use crate::audio::coreaudio::{list_audio_devices, start_coreaudio, AudioDeviceInventory};
use crate::audio::virtual_wire::start_virtual_wire;
use crate::audio::{ActiveAudioHandle, LiveAudioParams};
use crate::config::{AppConfig, DuplexMode, NodeRole};
use crate::dsp::framing::{summarize_packet, FLAG_IPV4, FLAG_TEST};
use crate::dsp::fsk::{CpfskDemodulator, CpfskModulator, FskProfile};
use crate::dsp::handshake::{synthesize_dialup_handshake, DIAL_NUMBER};
use crate::net::nat::LoopbackNatRule;
use crate::net::utun::UtunDevice;
use crate::telemetry::{LinkState, NodeTelemetry, SharedTelemetry};

/// Outbound packet item queued for modulation.
#[derive(Clone, Debug)]
pub struct TxPacket {
    pub flags: u8,
    pub payload: Vec<u8>,
}

struct RunningSession {
    stop: Arc<AtomicBool>,
    _audio: ActiveAudioHandle,
    tx_a_sender: Sender<TxPacket>,
    tx_b_sender: Option<Sender<TxPacket>>,
    handshake_trigger: Sender<()>,
    workers: Vec<JoinHandle<()>>,
}

impl RunningSession {
    fn shutdown(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
    }
}

/// High-level controller manipulated by both the Dear ImGui dashboard and headless CLI mode.
pub struct ModemEngine {
    pub config: AppConfig,
    pub telemetry: SharedTelemetry,
    pub audio_params: LiveAudioParams,
    pub filter_multicast: Arc<AtomicBool>,
    pub devices: AudioDeviceInventory,
    session: Option<RunningSession>,
    test_seq: u64,
}

impl ModemEngine {
    pub fn new(config: AppConfig) -> Self {
        let (node_a, node_b) = build_initial_node_telemetry(&config);
        let telemetry = SharedTelemetry::new(node_a, node_b);
        let audio_params = LiveAudioParams::new(
            config.monitor_enabled,
            config.monitor_volume,
            config.snr_db,
        );
        let filter_multicast = Arc::new(AtomicBool::new(config.filter_multicast));
        let devices = list_audio_devices();

        telemetry.push_log(format!(
            "modem-tun initialized | mode={} | preset={} | duplex={}",
            if config.is_loopback {
                "loopback"
            } else {
                config.node_role.label()
            },
            config.preset.label(),
            config.duplex.label()
        ));

        if !devices.duplex_devices.is_empty() {
            telemetry.push_log(format!(
                "Detected duplex audio devices: {}",
                devices.duplex_devices.join(", ")
            ));
        }

        Self {
            config,
            telemetry,
            audio_params,
            filter_multicast,
            devices,
            session: None,
            test_seq: 0,
        }
    }

    pub fn refresh_devices(&mut self) {
        self.devices = list_audio_devices();
        self.telemetry.push_log(format!(
            "Refreshed audio inventory ({} duplex devices)",
            self.devices.duplex_devices.len()
        ));
    }

    pub fn is_running(&self) -> bool {
        self.session.is_some()
    }

    /// Dial, open audio & `utun` interfaces, optionally play the retro handshake, and bring link online.
    pub fn connect(&mut self) -> Result<(), String> {
        self.hang_up();

        // Enforce stereo split for Hyper9600 (9600 bps uses full 0..20 kHz band).
        if self.config.duplex == DuplexMode::FddMono && !self.config.preset.supports_fdd_mono() {
            self.config.duplex = DuplexMode::StereoSplit;
            self.telemetry
                .push_log("Switched duplex mode to Stereo Split (required for hyper-9600)");
        }

        let (mut node_a_tel, mut node_b_tel) = build_initial_node_telemetry(&self.config);

        // 1. Open macOS utun interfaces unless running in --no-tun dry-run mode.
        let (utun_a, utun_b) = if self.config.no_tun {
            self.telemetry
                .push_log("Dry-run (--no-tun): skipping utun creation; use Test Frame buttons to test audio DSP");
            (None, None)
        } else if self.config.is_loopback {
            let a_local = Ipv4Addr::new(10, 66, 0, 1);
            let a_peer = Ipv4Addr::new(10, 66, 0, 2);
            let b_local = Ipv4Addr::new(10, 66, 1, 1);
            let b_peer = Ipv4Addr::new(10, 66, 1, 2);

            match (
                UtunDevice::open(a_local, a_peer, self.config.mtu),
                UtunDevice::open(b_local, b_peer, self.config.mtu),
            ) {
                (Ok(ua), Ok(ub)) => {
                    node_a_tel.interface_name = ua.name().to_string();
                    if let Some(ref mut nb) = node_b_tel {
                        nb.interface_name = ub.name().to_string();
                    }
                    self.telemetry.push_log(format!(
                        "Opened {} ({} -> {}) and {} ({} -> {}) MTU {}",
                        ua.name(),
                        a_local,
                        a_peer,
                        ub.name(),
                        b_local,
                        b_peer,
                        self.config.mtu
                    ));
                    (Some(Arc::new(ua)), Some(Arc::new(ub)))
                }
                (Err(e), _) | (_, Err(e)) => {
                    let msg = format!(
                        "Could not open macOS utun interfaces ({}). Run with `sudo` for live IP routing, or continuing in --no-tun dry-run mode.",
                        e
                    );
                    self.telemetry.push_log(msg);
                    (None, None)
                }
            }
        } else {
            let local_ip: Ipv4Addr = self
                .config
                .local_ip
                .parse()
                .map_err(|e| format!("Invalid local IP '{}': {}", self.config.local_ip, e))?;
            let peer_ip: Ipv4Addr = self
                .config
                .peer_ip
                .parse()
                .map_err(|e| format!("Invalid peer IP '{}': {}", self.config.peer_ip, e))?;

            match UtunDevice::open(local_ip, peer_ip, self.config.mtu) {
                Ok(ua) => {
                    node_a_tel.interface_name = ua.name().to_string();
                    self.telemetry.push_log(format!(
                        "Opened {} ({} -> {}) MTU {}",
                        ua.name(),
                        local_ip,
                        peer_ip,
                        self.config.mtu
                    ));
                    (Some(Arc::new(ua)), None)
                }
                Err(e) => {
                    let msg = format!(
                        "Could not open utun ({}). Run with `sudo` for live IP routing; continuing in audio dry-run mode.",
                        e
                    );
                    self.telemetry.push_log(msg);
                    (None, None)
                }
            }
        };

        self.telemetry.reset_nodes(node_a_tel, node_b_tel);

        // 2. Start audio backend (CoreAudio or Virtual Wire simulator).
        let (audio_handle, endpoints) = if self.config.virtual_wire {
            let (vw, eps) = start_virtual_wire(self.config.duplex, self.audio_params.clone(), true);
            self.telemetry.set_active_backend(vw.label.clone());
            self.telemetry.push_log(format!("Audio backend started: {}", vw.label));
            (ActiveAudioHandle::VirtualWire(vw), eps)
        } else {
            let (ca, eps) = start_coreaudio(
                self.config.preferred_device.as_deref(),
                self.config.duplex,
                self.audio_params.clone(),
            )?;
            self.telemetry.set_active_backend(ca.device_label.clone());
            self.telemetry
                .push_log(format!("Audio backend started: {}", ca.device_label));
            if let Some(ref mon) = ca.monitor_label {
                self.telemetry
                    .push_log(format!("Speaker monitor output ready: {}", mon));
            }
            (ActiveAudioHandle::CoreAudio(ca), eps)
        };

        let stop = Arc::new(AtomicBool::new(false));
        let (tx_a_sender, tx_a_receiver) = bounded::<TxPacket>(32);
        let (tx_b_sender, tx_b_receiver) = if self.config.is_loopback {
            let (s, r) = bounded::<TxPacket>(32);
            (Some(s), Some(r))
        } else {
            (None, None)
        };
        let (hs_tx, hs_rx) = bounded::<()>(4);

        let mut workers = Vec::new();

        // 3. Handshake synthesizer / monitor player thread.
        let mut mon_extra_tx = endpoints.monitor_extra_tx;
        let stop_hs = stop.clone();
        let tel_hs = self.telemetry.clone();
        let play_initial_handshake = self.config.handshake_enabled;
        let link_online_gate = Arc::new(AtomicBool::new(!play_initial_handshake));
        let gate_hs = link_online_gate.clone();

        if play_initial_handshake {
            self.telemetry.set_link_state(LinkState::Handshaking);
            let _ = hs_tx.try_send(());
        } else {
            self.telemetry.set_link_state(LinkState::Online);
        }

        workers.push(
            thread::Builder::new()
                .name("modem-handshake".to_string())
                .spawn(move || {
                    let sfx = synthesize_dialup_handshake();
                    let mut first = true;
                    while !stop_hs.load(Ordering::Relaxed) {
                        match hs_rx.recv_timeout(Duration::from_millis(50)) {
                            Ok(()) => {
                                tel_hs.push_log(format!(
                                    "Dialing {} (DTMF + V.25 + V.90 handshake)...",
                                    DIAL_NUMBER
                                ));
                                let mut idx = 0;
                                while idx < sfx.len() && !stop_hs.load(Ordering::Relaxed) {
                                    let end = (idx + 480).min(sfx.len());
                                    let chunk = &sfx[idx..end];
                                    for &s in chunk {
                                        while mon_extra_tx.try_push(s).is_err() {
                                            if stop_hs.load(Ordering::Relaxed) {
                                                break;
                                            }
                                            thread::sleep(Duration::from_millis(2));
                                        }
                                    }
                                    idx = end;
                                    thread::sleep(Duration::from_millis(9));
                                }
                                // Brief pause so the handshake tail clears the audio ring before carrier data starts.
                                thread::sleep(Duration::from_millis(120));
                                if first && !stop_hs.load(Ordering::Relaxed) {
                                    first = false;
                                    gate_hs.store(true, Ordering::Relaxed);
                                    tel_hs.set_link_state(LinkState::Online);
                                    tel_hs.push_log("CARRIER LOCKED - Link is ONLINE!");
                                }
                            }
                            Err(_) => {}
                        }
                    }
                })
                .expect("Failed to spawn handshake worker"),
        );

        // 4. Spawn DSP + TUN workers according to topology.
        if self.config.is_loopback {
            let (prof_a_tx, prof_a_rx) = FskProfile::tx_rx_for_role(
                self.config.preset,
                self.config.duplex,
                NodeRole::Caller,
            );
            let (prof_b_tx, prof_b_rx) = FskProfile::tx_rx_for_role(
                self.config.preset,
                self.config.duplex,
                NodeRole::Answerer,
            );

            // Node A TX -> Ch 0
            workers.push(spawn_tx_worker(
                "node-a-tx",
                false,
                0,
                prof_a_tx,
                tx_a_receiver,
                endpoints.tx_ch0,
                self.telemetry.clone(),
                stop.clone(),
                link_online_gate.clone(),
            ));

            // Node B TX -> Ch 1
            workers.push(spawn_tx_worker(
                "node-b-tx",
                true,
                1,
                prof_b_tx,
                tx_b_receiver.unwrap(),
                endpoints.tx_ch1,
                self.telemetry.clone(),
                stop.clone(),
                link_online_gate.clone(),
            ));

            // Node B RX <- Ch 0 (applies Loopback NAT A->B)
            workers.push(spawn_rx_worker(
                "node-b-rx",
                true,
                0,
                "A -> B",
                prof_b_rx,
                endpoints.rx_ch0,
                utun_b.clone(),
                Some(LoopbackNatRule::for_node_b_rx()),
                self.telemetry.clone(),
                stop.clone(),
            ));

            // Node A RX <- Ch 1 (applies Loopback NAT B->A)
            workers.push(spawn_rx_worker(
                "node-a-rx",
                false,
                1,
                "B -> A",
                prof_a_rx,
                endpoints.rx_ch1,
                utun_a.clone(),
                Some(LoopbackNatRule::for_node_a_rx()),
                self.telemetry.clone(),
                stop.clone(),
            ));

            if let Some(ua) = utun_a {
                workers.push(spawn_utun_reader(
                    "utun-a-reader",
                    false,
                    ua,
                    tx_a_sender.clone(),
                    self.filter_multicast.clone(),
                    self.telemetry.clone(),
                    stop.clone(),
                ));
            }
            if let Some(ub) = utun_b {
                workers.push(spawn_utun_reader(
                    "utun-b-reader",
                    true,
                    ub,
                    tx_b_sender.clone().unwrap(),
                    self.filter_multicast.clone(),
                    self.telemetry.clone(),
                    stop.clone(),
                ));
            }
        } else {
            // Single-endpoint two-machine mode.
            let role = self.config.node_role;
            let (prof_tx, prof_rx) =
                FskProfile::tx_rx_for_role(self.config.preset, self.config.duplex, role);

            let (tx_prod, rx_cons, tx_ch_idx, rx_ch_idx, rx_dir) = match role {
                NodeRole::Caller => (endpoints.tx_ch0, endpoints.rx_ch1, 0, 1, "PEER -> CALLER"),
                NodeRole::Answerer => (endpoints.tx_ch1, endpoints.rx_ch0, 1, 0, "PEER -> ANSWER"),
            };

            workers.push(spawn_tx_worker(
                "node-tx",
                false,
                tx_ch_idx,
                prof_tx,
                tx_a_receiver,
                tx_prod,
                self.telemetry.clone(),
                stop.clone(),
                link_online_gate.clone(),
            ));

            workers.push(spawn_rx_worker(
                "node-rx",
                false,
                rx_ch_idx,
                rx_dir,
                prof_rx,
                rx_cons,
                utun_a.clone(),
                None, // Transparent mode (no NAT) for two-machine operation.
                self.telemetry.clone(),
                stop.clone(),
            ));

            if let Some(ua) = utun_a {
                workers.push(spawn_utun_reader(
                    "utun-reader",
                    false,
                    ua,
                    tx_a_sender.clone(),
                    self.filter_multicast.clone(),
                    self.telemetry.clone(),
                    stop.clone(),
                ));
            }
        }

        self.session = Some(RunningSession {
            stop,
            _audio: audio_handle,
            tx_a_sender,
            tx_b_sender,
            handshake_trigger: hs_tx,
            workers,
        });

        Ok(())
    }

    /// Gracefully tear down threads, audio streams, and `utun` interfaces.
    pub fn hang_up(&mut self) {
        if let Some(sess) = self.session.take() {
            self.telemetry.push_log("Hanging up modem link...");
            sess.shutdown();
            self.telemetry.set_link_state(LinkState::Idle);
            self.telemetry.set_active_backend("Disconnected");
            self.telemetry.push_log("Link disconnected (ON-HOOK)");
        }
    }

    /// Trigger another playback of the retro dial-up handshake sound while connected.
    pub fn replay_handshake(&self) {
        if let Some(ref sess) = self.session {
            let _ = sess.handshake_trigger.try_send(());
        } else {
            self.telemetry
                .push_log("Dial & Connect first to play the handshake sound");
        }
    }

    /// Inject a built-in test frame through the live audio modulator/demodulator pipeline.
    pub fn send_test_frame(&mut self, from_node_b: bool) {
        let Some(ref sess) = self.session else {
            self.telemetry
                .push_log("Cannot send test frame while link is IDLE");
            return;
        };
        self.test_seq += 1;
        let payload = format!(
            "ATDT-PING #{} [{}] {:.0}bps",
            self.test_seq,
            if from_node_b { "B->A" } else { "A->B" },
            self.config.preset.bitrate_bps()
        )
        .into_bytes();

        let target = if from_node_b {
            sess.tx_b_sender.as_ref().unwrap_or(&sess.tx_a_sender)
        } else {
            &sess.tx_a_sender
        };

        let _ = target.try_send(TxPacket {
            flags: FLAG_TEST,
            payload,
        });
    }

    /// Send a burst of test frames in both directions (great for filling the constellation diagram).
    pub fn send_constellation_burst(&mut self) {
        let is_loopback = self.config.is_loopback;
        for i in 0..4 {
            self.send_test_frame(is_loopback && i % 2 == 1);
        }
    }

    /// Return the active RX FskProfile for Node A / Node B (used by GUI to render frequency guides & constellation targets).
    pub fn active_rx_profile(&self, is_node_b: bool) -> FskProfile {
        let role = if self.config.is_loopback {
            if is_node_b {
                NodeRole::Answerer
            } else {
                NodeRole::Caller
            }
        } else {
            self.config.node_role
        };
        let (_tx, rx) = FskProfile::tx_rx_for_role(self.config.preset, self.config.duplex, role);
        rx
    }

    pub fn active_tx_profile(&self, is_node_b: bool) -> FskProfile {
        let role = if self.config.is_loopback {
            if is_node_b {
                NodeRole::Answerer
            } else {
                NodeRole::Caller
            }
        } else {
            self.config.node_role
        };
        let (tx, _rx) = FskProfile::tx_rx_for_role(self.config.preset, self.config.duplex, role);
        tx
    }
}

impl Drop for ModemEngine {
    fn drop(&mut self) {
        self.hang_up();
    }
}

fn build_initial_node_telemetry(config: &AppConfig) -> (NodeTelemetry, Option<NodeTelemetry>) {
    if config.is_loopback {
        (
            NodeTelemetry::new("Node A (Caller)", "10.66.0.1", "10.66.0.2"),
            Some(NodeTelemetry::new("Node B (Answerer)", "10.66.1.1", "10.66.1.2")),
        )
    } else {
        (
            NodeTelemetry::new(
                format!("Local ({})", config.node_role.label()),
                config.local_ip.clone(),
                config.peer_ip.clone(),
            ),
            None,
        )
    }
}

fn spawn_utun_reader(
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

#[allow(clippy::too_many_arguments)]
fn spawn_tx_worker(
    thread_name: &str,
    is_node_b: bool,
    _channel_idx: usize,
    profile: FskProfile,
    rx_packets: Receiver<TxPacket>,
    mut audio_tx: ringbuf::HeapProd<f32>,
    telemetry: SharedTelemetry,
    stop: Arc<AtomicBool>,
    online_gate: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            let mut modulator = CpfskModulator::new(profile);
            // Small inter-frame silence gap (6 ms = 288 samples) so demodulator cleanly resets between bursts.
            let gap = vec![0.0f32; 288];

            while !stop.load(Ordering::Relaxed) {
                if !online_gate.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
                match rx_packets.recv_timeout(Duration::from_millis(30)) {
                    Ok(pkt) => {
                        let depth = rx_packets.len();
                        telemetry.update_node(is_node_b, |n| {
                            n.tx_queue_depth = depth;
                            n.record_tx(pkt.payload.len());
                        });

                        let samples = modulator.modulate_frame(pkt.flags, &pkt.payload);
                        push_samples_blocking(&mut audio_tx, &samples, &stop);
                        push_samples_blocking(&mut audio_tx, &gap, &stop);
                    }
                    Err(_) => {
                        telemetry.update_node(is_node_b, |n| n.tx_queue_depth = 0);
                    }
                }
            }
        })
        .expect("Failed to spawn TX worker")
}

#[allow(clippy::too_many_arguments)]
fn spawn_rx_worker(
    thread_name: &str,
    is_node_b: bool,
    channel_idx: usize,
    direction_label: &'static str,
    profile: FskProfile,
    mut audio_rx: ringbuf::HeapCons<f32>,
    utun: Option<Arc<UtunDevice>>,
    nat_rule: Option<LoopbackNatRule>,
    telemetry: SharedTelemetry,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            let mut demod = CpfskDemodulator::new(profile);
            let mut chunk = vec![0.0f32; 256];

            while !stop.load(Ordering::Relaxed) {
                let mut count = 0;
                while count < chunk.len() {
                    if let Some(s) = audio_rx.try_pop() {
                        chunk[count] = s;
                        count += 1;
                    } else {
                        break;
                    }
                }

                if count == 0 {
                    thread::sleep(Duration::from_millis(3));
                    continue;
                }

                let slice = &chunk[..count];
                telemetry.push_waveform(channel_idx, slice);

                let out = demod.process_samples(slice);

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
                });

                for mut frame in out.frames {
                    if frame.crc_ok {
                        let (proto, summary) = summarize_packet(frame.flags, &frame.payload);
                        telemetry.update_node(is_node_b, |n| n.record_rx_ok(frame.payload.len()));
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

                        if frame.flags != FLAG_TEST {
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
                    } else {
                        telemetry.update_node(is_node_b, |n| n.record_crc_error());
                        telemetry.record_packet(
                            direction_label,
                            "CRC-ERR",
                            format!("Corrupted frame ({} bytes dropped)", frame.payload.len()),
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

fn push_samples_blocking(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModemPreset;
    use crate::dsp::framing::FLAG_IPV4;

    #[test]
    fn virtual_wire_full_stack_20_packets_lossless() {
        let params = LiveAudioParams::new(false, 0.0, 45.0);
        let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params, false);

        let (prof_a_tx, prof_a_rx) =
            FskProfile::tx_rx_for_role(ModemPreset::Turbo4800, DuplexMode::StereoSplit, NodeRole::Caller);
        let (prof_b_tx, prof_b_rx) =
            FskProfile::tx_rx_for_role(ModemPreset::Turbo4800, DuplexMode::StereoSplit, NodeRole::Answerer);

        let stop = Arc::new(AtomicBool::new(false));
        let gate = Arc::new(AtomicBool::new(true));
        let tel = SharedTelemetry::new(
            NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
            Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
        );

        let (tx_a_s, tx_a_r) = bounded(32);
        let (tx_b_s, tx_b_r) = bounded(32);

        let h1 = spawn_tx_worker("t1", false, 0, prof_a_tx, tx_a_r, eps.tx_ch0, tel.clone(), stop.clone(), gate.clone());
        let h2 = spawn_tx_worker("t2", true, 1, prof_b_tx, tx_b_r, eps.tx_ch1, tel.clone(), stop.clone(), gate);
        let h3 = spawn_rx_worker("r1", true, 0, "A->B", prof_b_rx, eps.rx_ch0, None, None, tel.clone(), stop.clone());
        let h4 = spawn_rx_worker("r2", false, 1, "B->A", prof_a_rx, eps.rx_ch1, None, None, tel.clone(), stop.clone());

        // Send 6 packets each direction concurrently over real-time 48 kHz Virtual Wire.
        for i in 0..6u8 {
            let mut p = vec![0x45u8; 40];
            p[19] = i;
            tx_a_s.send(TxPacket { flags: FLAG_IPV4, payload: p.clone() }).unwrap();
            tx_b_s.send(TxPacket { flags: FLAG_IPV4, payload: p }).unwrap();
        }

        // Wait up to 3.5 seconds for all 12 packets (6 each way) to arrive.
        let start = std::time::Instant::now();
        loop {
            let snap = tel.snapshot();
            let nb = snap.node_b.as_ref().unwrap();
            if snap.node_a.rx_packets >= 6 && nb.rx_packets >= 6 {
                break;
            }
            if start.elapsed() > Duration::from_secs(4) {
                panic!(
                    "Timed out waiting for Virtual Wire packets: A_rx={}, B_rx={}, A_crc={}, B_crc={}",
                    snap.node_a.rx_packets, nb.rx_packets, snap.node_a.crc_errors, nb.crc_errors
                );
            }
            thread::sleep(Duration::from_millis(25));
        }

        stop.store(true, Ordering::Relaxed);
        let _ = h1.join();
        let _ = h2.join();
        let _ = h3.join();
        let _ = h4.join();
        drop(vw);

        let snap = tel.snapshot();
        assert_eq!(snap.node_a.crc_errors, 0);
        assert_eq!(snap.node_b.unwrap().crc_errors, 0);
    }
}
