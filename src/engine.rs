//! Modem runtime engine coordinating `utun` interfaces, real two-way over-audio handshaking,
//! CPFSK / QAM TX/RX workers, audio backends, and live telemetry updates.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use ringbuf::traits::{Consumer, Producer};

use crate::audio::coreaudio::{list_audio_devices, start_coreaudio, AudioDeviceInventory};
use crate::audio::virtual_wire::start_virtual_wire;
use crate::audio::{ActiveAudioHandle, LiveAudioParams};
use crate::config::{AppConfig, DuplexMode, HandshakeStyle, ModemPreset, NodeRole, Vx1Tier};
use crate::dsp::framing::{summarize_packet, FLAG_IPV4, FLAG_TEST};
use crate::dsp::handshake::{run_answerer_handshake, run_caller_handshake};
use crate::dsp::modem::{
    build_tx_rx_modems_for_tier, visual_spec_for_tier, ModemDemodulator, ModemModulator,
    ModemVisualSpec,
};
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
            config.pstn_filter,
        );
        let filter_multicast = Arc::new(AtomicBool::new(config.filter_multicast));
        let devices = list_audio_devices();

        telemetry.push_log(format!(
            "modem-tun ready | mode={} | preset={} | duplex={} | handshake={}",
            if config.is_loopback {
                "loopback"
            } else {
                config.node_role.label()
            },
            config.preset.label(),
            config.duplex.label(),
            config.handshake_style.label()
        ));

        if !devices.duplex_devices.is_empty() {
            telemetry.push_log(format!(
                "Duplex audio devices: {}",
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

    /// Dial, open audio & `utun` interfaces, run the live two-way acoustic handshake, and bring link online.
    pub fn connect(&mut self) -> Result<(), String> {
        self.hang_up();

        // Enforce Stereo Split (4-wire) for full-voiceband standards (Bell 202, V.29, V.32).
        if self.config.duplex == DuplexMode::FddMono && !self.config.preset.supports_fdd_mono() {
            self.config.duplex = DuplexMode::StereoSplit;
            self.telemetry.push_log(format!(
                "Switched duplex to Stereo Split (required for {})",
                self.config.preset.label()
            ));
        }

        let (mut node_a_tel, mut node_b_tel) = build_initial_node_telemetry(&self.config);

        // 1. Open macOS utun interfaces unless running in --no-tun dry-run mode.
        let (utun_a, utun_b) = if self.config.no_tun {
            self.telemetry
                .push_log("Dry-run (--no-tun): skipping utun creation; use Test/Burst to test DSP");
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
                    self.telemetry.push_log(format!(
                        "Could not open macOS utun ({}). Continuing in dry-run mode (run with sudo for IP routing).",
                        e
                    ));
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
                    self.telemetry.push_log(format!(
                        "Could not open utun ({}). Continuing in dry-run mode.",
                        e
                    ));
                    (None, None)
                }
            }
        };

        self.telemetry.reset_nodes(node_a_tel, node_b_tel);
        self.telemetry.set_negotiated_vx1_tier(
            if self.config.preset == ModemPreset::Vx1HyperBand
                && self.config.handshake_style == HandshakeStyle::Off
            {
                Some(Vx1Tier::T4Turbo80k)
            } else {
                None
            },
        );

        // 2. Start audio backend (CoreAudio or Virtual Wire simulator).
        let (audio_handle, endpoints) = if self.config.virtual_wire {
            let (vw, eps) = start_virtual_wire(self.config.duplex, self.audio_params.clone(), true);
            self.telemetry.set_active_backend(vw.label.clone());
            self.telemetry.push_log(format!("Audio: {}", vw.label));
            (ActiveAudioHandle::VirtualWire(vw), eps)
        } else {
            let (ca, eps) = start_coreaudio(
                self.config.preferred_device.as_deref(),
                self.config.duplex,
                self.audio_params.clone(),
            )?;
            self.telemetry.set_active_backend(ca.device_label.clone());
            self.telemetry.push_log(format!("Audio: {}", ca.device_label));
            if let Some(ref mon) = ca.monitor_label {
                self.telemetry.push_log(format!("Monitor output: {}", mon));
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

        let handshake_style = self.config.handshake_style;
        if handshake_style == HandshakeStyle::Off {
            self.telemetry.set_link_state(LinkState::Online);
            self.telemetry
                .push_log("Handshake disabled - Link is ONLINE immediately");
        } else if !self.config.is_loopback && self.config.node_role == NodeRole::Answerer {
            self.telemetry.set_link_state(LinkState::WaitingForCall);
            self.telemetry.set_handshake_stage("Waiting for DTMF");
        } else {
            self.telemetry.set_link_state(LinkState::Handshaking);
            self.telemetry.set_handshake_stage("Initializing");
        }

        let mut workers = Vec::new();
        let preset = self.config.preset;

        // 3. Spawn per-node lifecycle workers (Handshake -> Online TX/RX).
        if self.config.is_loopback {
            let ready_count = Arc::new(AtomicUsize::new(0));
            let failed_flag = Arc::new(AtomicBool::new(false));

            // Node A (Caller): TX=Ch0, RX=Ch1
            workers.push(spawn_node_lifecycle(
                "node-a-lifecycle",
                false,
                NodeRole::Caller,
                1,
                "B -> A",
                preset,
                handshake_style,
                true,
                endpoints.tx_ch0,
                endpoints.rx_ch1,
                tx_a_receiver,
                utun_a.clone(),
                Some(LoopbackNatRule::for_node_a_rx()),
                ready_count.clone(),
                2,
                failed_flag.clone(),
                self.telemetry.clone(),
                stop.clone(),
            ));

            // Node B (Answerer): TX=Ch1, RX=Ch0
            workers.push(spawn_node_lifecycle(
                "node-b-lifecycle",
                true,
                NodeRole::Answerer,
                0,
                "A -> B",
                preset,
                handshake_style,
                true,
                endpoints.tx_ch1,
                endpoints.rx_ch0,
                tx_b_receiver.unwrap(),
                utun_b.clone(),
                Some(LoopbackNatRule::for_node_b_rx()),
                ready_count,
                2,
                failed_flag,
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
            let role = self.config.node_role;
            let (tx_prod, rx_cons, rx_ch_idx, rx_dir) = match role {
                NodeRole::Caller => (endpoints.tx_ch0, endpoints.rx_ch1, 1, "PEER -> CALLER"),
                NodeRole::Answerer => (endpoints.tx_ch1, endpoints.rx_ch0, 0, "PEER -> ANSWER"),
            };

            let ready_count = Arc::new(AtomicUsize::new(0));
            let failed_flag = Arc::new(AtomicBool::new(false));

            workers.push(spawn_node_lifecycle(
                "node-lifecycle",
                false,
                role,
                rx_ch_idx,
                rx_dir,
                preset,
                handshake_style,
                false,
                tx_prod,
                rx_cons,
                tx_a_receiver,
                utun_a.clone(),
                None,
                ready_count,
                1,
                failed_flag,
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
            self.telemetry.set_negotiated_vx1_tier(None);
            self.telemetry.push_log("Link disconnected (IDLE)");
        }
    }

    /// Hang up and trigger a fresh two-way over-audio handshake.
    pub fn redial(&mut self) -> Result<(), String> {
        if self.config.handshake_style == HandshakeStyle::Off {
            self.config.handshake_style = HandshakeStyle::Auto;
        }
        self.connect()
    }

    /// Inject a built-in test frame through the live audio modulator/demodulator pipeline.
    pub fn send_test_frame(&mut self, from_node_b: bool) {
        let Some(ref sess) = self.session else {
            self.telemetry
                .push_log("Cannot send test frame while link is IDLE");
            return;
        };
        if self.telemetry.snapshot().link_state != LinkState::Online {
            self.telemetry
                .push_log("Wait until handshake completes (ONLINE) before sending test frames");
            return;
        }
        self.test_seq += 1;
        let active_bps = if self.config.preset == ModemPreset::Vx1HyperBand {
            self.telemetry
                .negotiated_vx1_tier()
                .map(|t| t.bitrate_bps())
                .unwrap_or_else(|| self.config.preset.bitrate_bps())
        } else {
            self.config.preset.bitrate_bps()
        };
        let payload = format!(
            "ATDT-PING #{} [{}] {:.0}bps",
            self.test_seq,
            if from_node_b { "B->A" } else { "A->B" },
            active_bps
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

    /// Return visual specification for rendering FFT markers and Constellation targets.
    pub fn visual_spec(&self, use_high_band: bool) -> ModemVisualSpec {
        let tier = self.telemetry.negotiated_vx1_tier();
        visual_spec_for_tier(self.config.preset, use_high_band, tier)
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

/// Runs the complete node lifecycle: live over-audio handshake -> seamless transition to TX/RX data workers.
#[allow(clippy::too_many_arguments)]
fn spawn_node_lifecycle(
    thread_name: &'static str,
    is_node_b: bool,
    role: NodeRole,
    rx_channel_idx: usize,
    direction_label: &'static str,
    preset: ModemPreset,
    handshake_style: HandshakeStyle,
    is_loopback: bool,
    mut audio_tx: ringbuf::HeapProd<f32>,
    mut audio_rx: ringbuf::HeapCons<f32>,
    rx_packets: Receiver<TxPacket>,
    utun: Option<Arc<UtunDevice>>,
    nat_rule: Option<LoopbackNatRule>,
    ready_count: Arc<AtomicUsize>,
    expected_ready: usize,
    failed_flag: Arc<AtomicBool>,
    telemetry: SharedTelemetry,
    stop: Arc<AtomicBool>,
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
            if handshake_style != HandshakeStyle::Off {
                let wait_timeout = if is_loopback {
                    Duration::from_secs(5)
                } else {
                    Duration::from_secs(15)
                };
                let hs_res = match role {
                    NodeRole::Caller => run_caller_handshake(
                        preset,
                        handshake_style,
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

                // Wait for peer node in loopback mode so both finish handshake before spawning RX.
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
            }

            // 2. Online Data Phase: hand audio_rx to a dedicated RX thread, run TX loop on this thread.
            let (modulator, demodulator) =
                build_tx_rx_modems_for_tier(preset, role, negotiated_vx1_tier);
            let rx_handle = spawn_rx_data_worker(
                &format!("{}-rx", thread_name),
                is_node_b,
                rx_channel_idx,
                direction_label,
                demodulator,
                audio_rx,
                utun,
                nat_rule,
                telemetry.clone(),
                stop.clone(),
            );

            // Only publish `LinkState::Online` once every node's RX worker is live and stale buffers are flushed.
            if handshake_style != HandshakeStyle::Off {
                let live = ready_count.fetch_add(1, Ordering::SeqCst) + 1;
                if live >= expected_ready * 2 && !failed_flag.load(Ordering::Relaxed) {
                    telemetry.clear_constellations();
                    telemetry.set_link_state(LinkState::Online);
                    let mode_desc = match negotiated_vx1_tier {
                        Some(t) => format!("V.X1 HyperBand [{}]", t.label()),
                        None => preset.label().to_string(),
                    };
                    telemetry.push_log(format!("CARRIER LOCKED - Link ONLINE ({})", mode_desc));
                }
            }

            run_tx_data_loop(
                is_node_b,
                modulator,
                rx_packets,
                audio_tx,
                telemetry,
                stop,
            );

            let _ = rx_handle.join();
        })
        .expect("Failed to spawn node lifecycle thread")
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

fn run_tx_data_loop(
    is_node_b: bool,
    mut modulator: Box<dyn ModemModulator>,
    rx_packets: Receiver<TxPacket>,
    mut audio_tx: ringbuf::HeapProd<f32>,
    telemetry: SharedTelemetry,
    stop: Arc<AtomicBool>,
) {
    let gap = vec![0.0f32; 480];
    while !stop.load(Ordering::Relaxed) {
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
}

#[allow(clippy::too_many_arguments)]
fn spawn_rx_data_worker(
    thread_name: &str,
    is_node_b: bool,
    channel_idx: usize,
    direction_label: &'static str,
    mut demod: Box<dyn ModemDemodulator>,
    mut audio_rx: ringbuf::HeapCons<f32>,
    utun: Option<Arc<UtunDevice>>,
    nat_rule: Option<LoopbackNatRule>,
    telemetry: SharedTelemetry,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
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

                        if frame.flags != FLAG_TEST && frame.flags != crate::dsp::framing::FLAG_CTRL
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
    use crate::dsp::framing::FLAG_IPV4;

    #[test]
    fn live_v8_v34_handshake_then_v29_data_over_virtual_wire() {
        let params = LiveAudioParams::new(false, 0.0, 28.0, true);
        let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params, false);

        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let tel = SharedTelemetry::new(
            NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
            Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
        );
        tel.set_link_state(LinkState::Handshaking);

        let (tx_a_s, tx_a_r) = bounded(32);
        let (tx_b_s, tx_b_r) = bounded(32);

        let ha = spawn_node_lifecycle(
            "hs-a",
            false,
            NodeRole::Caller,
            1,
            "B->A",
            ModemPreset::V29_9600,
            HandshakeStyle::ClassicV8V34,
            true,
            eps.tx_ch0,
            eps.rx_ch1,
            tx_a_r,
            None,
            None,
            ready.clone(),
            2,
            failed.clone(),
            tel.clone(),
            stop.clone(),
        );
        let hb = spawn_node_lifecycle(
            "hs-b",
            true,
            NodeRole::Answerer,
            0,
            "A->B",
            ModemPreset::V29_9600,
            HandshakeStyle::ClassicV8V34,
            true,
            eps.tx_ch1,
            eps.rx_ch0,
            tx_b_r,
            None,
            None,
            ready,
            2,
            failed,
            tel.clone(),
            stop.clone(),
        );

        // Wait up to 12 seconds for real-time 6.5s V.8+V.34 handshake to complete.
        let start = Instant::now();
        loop {
            let snap = tel.snapshot();
            if snap.link_state == LinkState::Online {
                break;
            }
            if snap.link_state == LinkState::NoCarrier {
                panic!("Handshake unexpectedly failed with NO CARRIER: {:?}", snap.logs);
            }
            if start.elapsed() > Duration::from_secs(12) {
                panic!("Handshake timed out: stage={} logs={:?}", snap.handshake_stage, snap.logs);
            }
            thread::sleep(Duration::from_millis(50));
        }

        // Verify both nodes measured real acoustic SNR during V.34 L1/L2 comb probing!
        let snap_hs = tel.snapshot();
        assert!(snap_hs.node_a.measured_snr_db.is_some());
        assert!(snap_hs.node_b.as_ref().unwrap().measured_snr_db.is_some());

        // Now send real IP packets over the negotiated V.29 9600 bps link.
        let base_a = snap_hs.node_a.rx_packets;
        let base_b = snap_hs.node_b.as_ref().unwrap().rx_packets;
        for i in 0..3u8 {
            let mut p = vec![0x45u8; 44];
            p[19] = i;
            tx_a_s.send(TxPacket { flags: FLAG_IPV4, payload: p.clone() }).unwrap();
            tx_b_s.send(TxPacket { flags: FLAG_IPV4, payload: p }).unwrap();
        }

        let data_start = Instant::now();
        loop {
            let snap = tel.snapshot();
            if snap.node_a.rx_packets >= base_a + 3
                && snap.node_b.as_ref().unwrap().rx_packets >= base_b + 3
            {
                break;
            }
            if data_start.elapsed() > Duration::from_secs(4) {
                panic!("Post-handshake IP packets timed out");
            }
            thread::sleep(Duration::from_millis(25));
        }

        stop.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();
        drop(vw);

        let final_snap = tel.snapshot();
        assert_eq!(final_snap.node_a.crc_errors, 0);
        assert_eq!(final_snap.node_b.unwrap().crc_errors, 0);
    }

    #[test]
    fn era_specific_v22bis_and_v32_handshakes_succeed() {
        for (preset, duplex) in [
            (ModemPreset::V22bis, DuplexMode::FddMono),
            (ModemPreset::V32_9600, DuplexMode::StereoSplit),
        ] {
            let params = LiveAudioParams::new(false, 0.0, 35.0, true);
            let (vw, eps) = start_virtual_wire(duplex, params, false);

            let stop = Arc::new(AtomicBool::new(false));
            let ready = Arc::new(AtomicUsize::new(0));
            let failed = Arc::new(AtomicBool::new(false));
            let tel = SharedTelemetry::new(
                NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
                Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
            );
            tel.set_link_state(LinkState::Handshaking);

            let (_tx_a_s, tx_a_r) = bounded(8);
            let (_tx_b_s, tx_b_r) = bounded(8);

            let ha = spawn_node_lifecycle(
                "era-a",
                false,
                NodeRole::Caller,
                1,
                "B->A",
                preset,
                HandshakeStyle::Auto,
                true,
                eps.tx_ch0,
                eps.rx_ch1,
                tx_a_r,
                None,
                None,
                ready.clone(),
                2,
                failed.clone(),
                tel.clone(),
                stop.clone(),
            );
            let hb = spawn_node_lifecycle(
                "era-b",
                true,
                NodeRole::Answerer,
                0,
                "A->B",
                preset,
                HandshakeStyle::Auto,
                true,
                eps.tx_ch1,
                eps.rx_ch0,
                tx_b_r,
                None,
                None,
                ready,
                2,
                failed,
                tel.clone(),
                stop.clone(),
            );

            let start = Instant::now();
            loop {
                let snap = tel.snapshot();
                if snap.link_state == LinkState::Online {
                    break;
                }
                if snap.link_state == LinkState::NoCarrier {
                    panic!("{:?} handshake failed: {:?}", preset, snap.logs);
                }
                if start.elapsed() > Duration::from_secs(10) {
                    panic!("{:?} handshake timed out: {:?}", preset, snap.logs);
                }
                thread::sleep(Duration::from_millis(50));
            }

            stop.store(true, Ordering::Relaxed);
            let _ = ha.join();
            let _ = hb.join();
            drop(vw);
        }
    }

    #[test]
    fn handshake_reports_no_carrier_on_0db_noise_line() {
        let params = LiveAudioParams::new(false, 0.0, 0.0, false);
        let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params, false);

        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let tel = SharedTelemetry::new(
            NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
            Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
        );
        tel.set_link_state(LinkState::Handshaking);

        let (_tx_a_s, tx_a_r) = bounded(8);
        let (_tx_b_s, tx_b_r) = bounded(8);

        let ha = spawn_node_lifecycle(
            "nc-a",
            false,
            NodeRole::Caller,
            1,
            "B->A",
            ModemPreset::V29_9600,
            HandshakeStyle::ClassicV8V34,
            true,
            eps.tx_ch0,
            eps.rx_ch1,
            tx_a_r,
            None,
            None,
            ready.clone(),
            2,
            failed.clone(),
            tel.clone(),
            stop.clone(),
        );
        let hb = spawn_node_lifecycle(
            "nc-b",
            true,
            NodeRole::Answerer,
            0,
            "A->B",
            ModemPreset::V29_9600,
            HandshakeStyle::ClassicV8V34,
            true,
            eps.tx_ch1,
            eps.rx_ch0,
            tx_b_r,
            None,
            None,
            ready,
            2,
            failed,
            tel.clone(),
            stop.clone(),
        );

        let start = Instant::now();
        loop {
            let snap = tel.snapshot();
            if snap.link_state == LinkState::NoCarrier {
                break;
            }
            if snap.link_state == LinkState::Online {
                panic!("Handshake should NOT succeed at 0 dB SNR");
            }
            if start.elapsed() > Duration::from_secs(10) {
                panic!("Expected NO CARRIER within 10s");
            }
            thread::sleep(Duration::from_millis(50));
        }

        stop.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();
        drop(vw);
    }

    #[test]
    fn live_vx1_handshake_negotiates_80k_clean_and_falls_back_on_pstn() {
        let scenarios: &[(&str, f32, bool, Vx1Tier)] = &[
            ("clean-wideband", 55.0, false, Vx1Tier::T4Turbo80k),
            ("noisy-16dB", 16.5, false, Vx1Tier::T1Robust16k),
            ("pstn-filtered", 55.0, true, Vx1Tier::VbPstn4800),
        ];

        for &(name, snr_db, pstn_on, expected_tier) in scenarios {
            let params = LiveAudioParams::new(false, 0.0, snr_db, pstn_on);
            let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params, false);

            let stop = Arc::new(AtomicBool::new(false));
            let ready = Arc::new(AtomicUsize::new(0));
            let failed = Arc::new(AtomicBool::new(false));
            let tel = SharedTelemetry::new(
                NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
                Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
            );
            tel.set_link_state(LinkState::Handshaking);

            let (tx_a_s, tx_a_r) = bounded(8);
            let (tx_b_s, tx_b_r) = bounded(8);

            let ha = spawn_node_lifecycle(
                "vx1-a",
                false,
                NodeRole::Caller,
                1,
                "B->A",
                ModemPreset::Vx1HyperBand,
                HandshakeStyle::Auto,
                true,
                eps.tx_ch0,
                eps.rx_ch1,
                tx_a_r,
                None,
                None,
                ready.clone(),
                2,
                failed.clone(),
                tel.clone(),
                stop.clone(),
            );
            let hb = spawn_node_lifecycle(
                "vx1-b",
                true,
                NodeRole::Answerer,
                0,
                "A->B",
                ModemPreset::Vx1HyperBand,
                HandshakeStyle::Auto,
                true,
                eps.tx_ch1,
                eps.rx_ch0,
                tx_b_r,
                None,
                None,
                ready,
                2,
                failed,
                tel.clone(),
                stop.clone(),
            );

            let start = Instant::now();
            loop {
                let snap = tel.snapshot();
                if snap.link_state == LinkState::Online {
                    break;
                }
                if snap.link_state == LinkState::NoCarrier {
                    panic!("V.X1 [{}] handshake failed: {:?}", name, snap.logs);
                }
                if start.elapsed() > Duration::from_secs(12) {
                    panic!("V.X1 [{}] handshake timed out: {:?}", name, snap.logs);
                }
                thread::sleep(Duration::from_millis(50));
            }

            let snap_online = tel.snapshot();
            assert_eq!(
                snap_online.negotiated_vx1_tier,
                Some(expected_tier),
                "V.X1 [{}] expected tier {:?}, got {:?}; logs: {:?}",
                name,
                expected_tier,
                snap_online.negotiated_vx1_tier,
                snap_online.logs
            );

            // Send live bidirectional frames over the negotiated tier and verify CRC-OK delivery.
            let msg_a = vec![0x5Au8; 256];
            let msg_b = vec![0xA5u8; 256];
            tx_a_s
                .send(TxPacket {
                    flags: FLAG_TEST,
                    payload: msg_a,
                })
                .unwrap();
            tx_b_s
                .send(TxPacket {
                    flags: FLAG_TEST,
                    payload: msg_b,
                })
                .unwrap();

            let data_start = Instant::now();
            loop {
                let snap = tel.snapshot();
                let ok_tests = snap
                    .packets
                    .iter()
                    .filter(|p| p.protocol == "TEST" && p.crc_ok)
                    .count();
                if ok_tests >= 2 {
                    break;
                }
                if data_start.elapsed() > Duration::from_secs(4) {
                    panic!(
                        "V.X1 [{}] data delivery failed (tier {:?}): pkts={:?}",
                        name, snap.negotiated_vx1_tier, snap.packets
                    );
                }
                thread::sleep(Duration::from_millis(40));
            }

            stop.store(true, Ordering::Relaxed);
            let _ = ha.join();
            let _ = hb.join();
            drop(vw);
        }
    }
}
