//! Modem runtime engine coordinating `utun` interfaces, real two-way over-audio handshaking,
//! CPFSK / QAM TX/RX workers, audio backends, and live telemetry updates.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use ringbuf::traits::{Consumer, Observer, Producer};

use crate::audio::coreaudio::{list_audio_devices, start_coreaudio, AudioDeviceInventory};
use crate::audio::virtual_wire::start_virtual_wire;
use crate::audio::{ActiveAudioHandle, LiveAudioParams};
use crate::config::{
    AppConfig, DuplexMode, HandshakeStyle, ModemPreset, NodeRole, Vx1Tier, Vx2Profile,
};
use crate::dsp::aec::{gen_aec_training_prbs, AecControl};
use crate::dsp::framing::{
    summarize_packet, FLAG_CTRL, FLAG_IPV4, FLAG_TEST, FLAG_V42_I, FLAG_V42_S,
};
use crate::dsp::handshake::{run_answerer_handshake, run_caller_handshake, DIAL_NUMBER};
use crate::dsp::modem::{
    build_tx_rx_modems_for_session, visual_spec_for_session, ModemDemodulator, ModemModulator,
    ModemVisualSpec,
};
use crate::dsp::ofdm::SraController;
use crate::dsp::v42::{V42Link, V42_I_HDR_LEN};
use crate::net::nat::LoopbackNatRule;
use crate::net::utun::UtunDevice;
use crate::telemetry::{LinkState, NodeTelemetry, SharedTelemetry};

/// Per-session link-layer options passed to node worker threads (Hayes S-registers + V.42/V.42bis).
#[derive(Clone, Debug)]
struct LinkOptions {
    dial_number: String,
    dtmf_duration_ms: u32,
    carrier_wait_secs: u32,
    v42_enabled: bool,
    v42bis_enabled: bool,
    sra_enabled: bool,
}

impl Default for LinkOptions {
    fn default() -> Self {
        Self {
            dial_number: DIAL_NUMBER.to_string(),
            dtmf_duration_ms: 68,
            carrier_wait_secs: 15,
            v42_enabled: true,
            v42bis_enabled: true,
            sra_enabled: true,
        }
    }
}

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
        audio_params.set_rx_gain(config.rx_gain);
        audio_params.set_rx_agc(config.rx_agc);
        audio_params.set_echo_blank_ms(config.echo_blank_ms);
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

        // Normalize mono duplex mode per standard:
        // - FDD-capable standards (Bell 103 / V.21 / V.22 / V.22bis) always use full-duplex FDD Mono.
        // - Single-band standards (Bell 202 / V.29 / V.32 / V.X1) always use echo-blanked Half-Duplex Mono.
        let normalized_duplex = self.config.duplex.normalize_for_preset(self.config.preset);
        if normalized_duplex != self.config.duplex {
            self.config.duplex = normalized_duplex;
            self.telemetry.push_log(format!(
                "Switched duplex to {} (optimal mono mode for {})",
                self.config.duplex.label(),
                self.config.preset.label()
            ));
        }

        let (mut node_a_tel, mut node_b_tel) = build_initial_node_telemetry(&self.config);

        // 1. Open virtual TUN interfaces unless running in --no-tun dry-run mode.
        let (utun_a, utun_b) = if self.config.no_tun {
            self.telemetry
                .push_log("Dry-run (--no-tun): skipping TUN creation; use Test/Burst to test DSP");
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
                        "Could not open virtual TUN ({}). Continuing in dry-run mode (elevate privileges for IP routing).",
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
                        "Could not open virtual TUN ({}). Continuing in dry-run mode.",
                        e
                    ));
                    (None, None)
                }
            }
        };

        self.telemetry.reset_nodes(node_a_tel, node_b_tel);
        self.telemetry
            .set_v42_mode(self.config.v42_enabled, self.config.v42bis_enabled);
        self.telemetry.set_negotiated_vx1_tier(
            if self.config.preset == ModemPreset::Vx1HyperBand
                && self.config.handshake_style == HandshakeStyle::Off
            {
                Some(Vx1Tier::T4Turbo80k)
            } else {
                None
            },
        );
        self.telemetry.set_negotiated_vx2_profile(
            if self.config.preset == ModemPreset::Vx2HyperOfdm
                && self.config.handshake_style == HandshakeStyle::Off
            {
                Some(Vx2Profile::turbo_48k_1024qam())
            } else {
                None
            },
        );

        // 2. Start audio backend (Host OS Audio or Virtual Wire simulator).
        let (audio_handle, endpoints) = if self.config.virtual_wire {
            let (vw, eps) = start_virtual_wire(self.config.duplex, self.audio_params.clone(), true);
            self.telemetry.set_active_backend(vw.label.clone());
            self.telemetry.push_log(format!("Audio: {}", vw.label));
            (ActiveAudioHandle::VirtualWire(vw), eps)
        } else {
            let (ca, eps) = start_coreaudio(
                self.config.preferred_output_device.as_deref(),
                self.config.preferred_input_device.as_deref(),
                self.config.duplex,
                self.config.is_loopback,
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
        let aec_mono = self.config.duplex == DuplexMode::AecFullDuplexMono;
        if handshake_style == HandshakeStyle::Off && !aec_mono {
            self.telemetry.set_link_state(LinkState::Online);
            self.telemetry
                .push_log("Handshake disabled - Link is ONLINE immediately");
        } else if handshake_style == HandshakeStyle::Off && aec_mono {
            self.telemetry.set_link_state(LinkState::Handshaking);
            self.telemetry.set_handshake_stage("AEC EC-TRN");
            self.telemetry
                .push_log("Handshake disabled - Running AEC EC-TRN echo calibration...");
        } else if !self.config.is_loopback && self.config.node_role == NodeRole::Answerer {
            self.telemetry.set_link_state(LinkState::WaitingForCall);
            self.telemetry.set_handshake_stage("Waiting for DTMF");
        } else {
            self.telemetry.set_link_state(LinkState::Handshaking);
            self.telemetry.set_handshake_stage("Initializing");
        }

        let mut workers = Vec::new();
        let preset = self.config.preset;
        let duplex = self.config.duplex;
        let link_opts = LinkOptions {
            dial_number: self.config.dial_number.clone(),
            dtmf_duration_ms: self.config.dtmf_duration_ms,
            carrier_wait_secs: self.config.carrier_wait_secs,
            v42_enabled: self.config.v42_enabled,
            v42bis_enabled: self.config.v42bis_enabled,
            sra_enabled: self.config.sra_enabled,
        };

        // 3. Spawn per-node lifecycle workers (Handshake -> Online TX/RX).
        if self.config.is_loopback {
            let ready_count = Arc::new(AtomicUsize::new(0));
            let failed_flag = Arc::new(AtomicBool::new(false));

            // Node A (Caller): TX=Ch0, RX=Ch1
            workers.push(spawn_node_lifecycle_with_options(
                "node-a-lifecycle",
                false,
                NodeRole::Caller,
                1,
                "B -> A",
                preset,
                duplex,
                handshake_style,
                true,
                endpoints.tx_ch0,
                endpoints.rx_ch1,
                endpoints.aec_caller,
                tx_a_receiver,
                utun_a.clone(),
                Some(LoopbackNatRule::for_node_a_rx()),
                ready_count.clone(),
                2,
                failed_flag.clone(),
                self.audio_params.clone(),
                self.telemetry.clone(),
                stop.clone(),
                link_opts.clone(),
            ));

            // Node B (Answerer): TX=Ch1, RX=Ch0
            workers.push(spawn_node_lifecycle_with_options(
                "node-b-lifecycle",
                true,
                NodeRole::Answerer,
                0,
                "A -> B",
                preset,
                duplex,
                handshake_style,
                true,
                endpoints.tx_ch1,
                endpoints.rx_ch0,
                endpoints.aec_answerer,
                tx_b_receiver.unwrap(),
                utun_b.clone(),
                Some(LoopbackNatRule::for_node_b_rx()),
                ready_count,
                2,
                failed_flag,
                self.audio_params.clone(),
                self.telemetry.clone(),
                stop.clone(),
                link_opts,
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
            let (tx_prod, rx_cons, aec_ctrl, rx_ch_idx, rx_dir) = match role {
                NodeRole::Caller => (
                    endpoints.tx_ch0,
                    endpoints.rx_ch1,
                    endpoints.aec_caller,
                    1,
                    "PEER -> CALLER",
                ),
                NodeRole::Answerer => (
                    endpoints.tx_ch1,
                    endpoints.rx_ch0,
                    endpoints.aec_answerer,
                    0,
                    "PEER -> ANSWER",
                ),
            };

            let ready_count = Arc::new(AtomicUsize::new(0));
            let failed_flag = Arc::new(AtomicBool::new(false));

            workers.push(spawn_node_lifecycle_with_options(
                "node-lifecycle",
                false,
                role,
                rx_ch_idx,
                rx_dir,
                preset,
                duplex,
                handshake_style,
                false,
                tx_prod,
                rx_cons,
                aec_ctrl,
                tx_a_receiver,
                utun_a.clone(),
                None,
                ready_count,
                1,
                failed_flag,
                self.audio_params.clone(),
                self.telemetry.clone(),
                stop.clone(),
                link_opts,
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
            self.telemetry.set_negotiated_vx2_profile(None);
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
        let active_bps = if self.config.preset == ModemPreset::Vx2HyperOfdm {
            self.telemetry
                .negotiated_vx2_profile()
                .map(|p| p.net_bitrate_bps())
                .unwrap_or_else(|| self.config.preset.bitrate_bps())
        } else if self.config.preset == ModemPreset::Vx1HyperBand {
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

    /// Transmit an arbitrary text string as a live `FLAG_TEST` frame (used by Online AT Terminal).
    pub fn send_custom_test_frame(&mut self, from_node_b: bool, text: &str) {
        let Some(ref sess) = self.session else {
            return;
        };
        if self.telemetry.snapshot().link_state != LinkState::Online {
            return;
        }
        let target = if from_node_b {
            sess.tx_b_sender.as_ref().unwrap_or(&sess.tx_a_sender)
        } else {
            &sess.tx_a_sender
        };
        let _ = target.try_send(TxPacket {
            flags: FLAG_TEST,
            payload: text.as_bytes().to_vec(),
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
        let vx2 = self.telemetry.negotiated_vx2_profile();
        visual_spec_for_session(self.config.preset, use_high_band, tier, vx2)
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
#[allow(clippy::too_many_arguments, dead_code)]
fn spawn_node_lifecycle(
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
fn spawn_node_lifecycle_with_options(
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
                    NodeRole::Caller => run_caller_handshake(
                        preset,
                        handshake_style,
                        &options.dial_number,
                        options.dtmf_duration_ms,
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
                half_duplex,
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
                audio_params,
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

#[allow(clippy::too_many_arguments)]
fn run_tx_data_loop(
    is_node_b: bool,
    role: NodeRole,
    half_duplex: bool,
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
    audio_params: LiveAudioParams,
    telemetry: SharedTelemetry,
    stop: Arc<AtomicBool>,
) {
    let gap = vec![0.0f32; 480];
    let mut last_tx_end: Option<Instant> = None;

    // Helper: transmit one framed payload over audio with Half-Duplex CSMA/echo-blanking protection.
    let transmit_wire = |flags: u8,
                         payload: &[u8],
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
    };

    while !stop.load(Ordering::Relaxed) {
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
                &mut modulator,
                &mut audio_tx,
                &mut last_tx_end,
            );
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
                    &mut modulator,
                    &mut audio_tx,
                    &mut last_tx_end,
                );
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
                let wire_body_len = wf.payload.len().saturating_sub(V42_I_HDR_LEN);
                telemetry.update_node(is_node_b, |n| {
                    n.tx_queue_depth = depth;
                    n.record_tx(wf.raw_len);
                    n.record_v42_comp_stats(wf.raw_len, wire_body_len, wf.compressed);
                });
                transmit_wire(
                    wf.flags,
                    &wf.payload,
                    &mut modulator,
                    &mut audio_tx,
                    &mut last_tx_end,
                );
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
                    &mut modulator,
                    &mut audio_tx,
                    &mut last_tx_end,
                );
                continue;
            }

            // Idle wait: sleep briefly or wake immediately when a new outbound packet arrives.
            if can_send {
                if let Ok(pkt) = rx_packets.recv_timeout(Duration::from_millis(12)) {
                    let wf = v42_arc.lock().unwrap().enqueue_new_i_frame(
                        pkt.flags,
                        &pkt.payload,
                        Instant::now(),
                    );
                    let depth = rx_packets.len();
                    let wire_body_len = wf.payload.len().saturating_sub(V42_I_HDR_LEN);
                    telemetry.update_node(is_node_b, |n| {
                        n.tx_queue_depth = depth;
                        n.record_tx(wf.raw_len);
                        n.record_v42_comp_stats(wf.raw_len, wire_body_len, wf.compressed);
                    });
                    transmit_wire(
                        wf.flags,
                        &wf.payload,
                        &mut modulator,
                        &mut audio_tx,
                        &mut last_tx_end,
                    );
                } else {
                    telemetry.update_node(is_node_b, |n| n.tx_queue_depth = rx_packets.len());
                }
            } else {
                telemetry.update_node(is_node_b, |n| n.tx_queue_depth = rx_packets.len());
                thread::sleep(Duration::from_millis(10));
            }
        } else {
            // Direct unbuffered mode (`AT&Q0` / `--no-v42`): transmit raw frames identically to legacy mode.
            match rx_packets.recv_timeout(Duration::from_millis(30)) {
                Ok(pkt) => {
                    let depth = rx_packets.len();
                    telemetry.update_node(is_node_b, |n| {
                        n.tx_queue_depth = depth;
                        n.record_tx(pkt.payload.len());
                    });
                    transmit_wire(
                        pkt.flags,
                        &pkt.payload,
                        &mut modulator,
                        &mut audio_tx,
                        &mut last_tx_end,
                    );
                }
                Err(_) => {
                    telemetry.update_node(is_node_b, |n| n.tx_queue_depth = 0);
                }
            }
        }
    }
    tx_blanking.store(false, Ordering::SeqCst);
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
    session_epoch: Instant,
    tx_blanking: Arc<AtomicBool>,
    rx_carrier_active: Arc<AtomicBool>,
    last_rx_activity_ms: Arc<AtomicU64>,
    v42_link: Option<Arc<Mutex<V42Link>>>,
    mut sra_ctrl: Option<SraController>,
    pending_sra_to_peer: Arc<Mutex<Option<Vx2Profile>>>,
    pending_local_tx_profile: Arc<Mutex<Option<Vx2Profile>>>,
    aec_ctrl: Option<Arc<AecControl>>,
    telemetry: SharedTelemetry,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            let mut chunk = vec![0.0f32; 256];
            let zeros = [0.0f32; 256];
            let mut last_aec_poll = Instant::now();

            while !stop.load(Ordering::Relaxed) {
                if let Some(ref ctrl) = aec_ctrl {
                    if last_aec_poll.elapsed() >= Duration::from_millis(200) {
                        last_aec_poll = Instant::now();
                        let erle = ctrl.erle_db();
                        let delay = ctrl.delay_ms();
                        let ir = ctrl.ir_preview();
                        telemetry.update_node(is_node_b, |n| {
                            n.aec_erle_db = erle;
                            n.aec_delay_ms = delay;
                            if !ir.is_empty() {
                                n.aec_ir_preview = ir;
                            }
                        });
                    }
                }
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
                    }
                    o
                };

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

/// Alternating silent Acoustic Echo Canceller training (`EC-TRN`) executed right before
/// `ONLINE` in [`DuplexMode::AecFullDuplexMono`].
///
/// - **Slot 1 (Caller trains, Answerer silent)**: Caller triggers `CMD_BEGIN_CAL`, sends a `420 ms`
///   flat-spectrum LFSR PRBS burst + `80 ms` tail, locks bulk delay + PBFDAF weights, and finishes.
/// - **Slot 2 (Answerer trains, Caller silent)**: Exact symmetric mirror for Answerer.
#[allow(clippy::too_many_arguments)]
fn run_aec_ec_trn(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::framing::FLAG_IPV4;

    #[test]
    fn live_v8_v34_handshake_then_v29_data_over_virtual_wire() {
        let params = LiveAudioParams::new(false, 0.0, 28.0, true);
        let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params.clone(), false);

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
            DuplexMode::StereoSplit,
            HandshakeStyle::ClassicV8V34,
            true,
            eps.tx_ch0,
            eps.rx_ch1,
            eps.aec_caller,
            tx_a_r,
            None,
            None,
            ready.clone(),
            2,
            failed.clone(),
            params.clone(),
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
            DuplexMode::StereoSplit,
            HandshakeStyle::ClassicV8V34,
            true,
            eps.tx_ch1,
            eps.rx_ch0,
            eps.aec_answerer,
            tx_b_r,
            None,
            None,
            ready,
            2,
            failed,
            params,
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
            let (vw, eps) = start_virtual_wire(duplex, params.clone(), false);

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
                duplex,
                HandshakeStyle::Auto,
                true,
                eps.tx_ch0,
                eps.rx_ch1,
                eps.aec_caller,
                tx_a_r,
                None,
                None,
                ready.clone(),
                2,
                failed.clone(),
                params.clone(),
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
                duplex,
                HandshakeStyle::Auto,
                true,
                eps.tx_ch1,
                eps.rx_ch0,
                eps.aec_answerer,
                tx_b_r,
                None,
                None,
                ready,
                2,
                failed,
                params,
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
        let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params.clone(), false);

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
            DuplexMode::StereoSplit,
            HandshakeStyle::ClassicV8V34,
            true,
            eps.tx_ch0,
            eps.rx_ch1,
            eps.aec_caller,
            tx_a_r,
            None,
            None,
            ready.clone(),
            2,
            failed.clone(),
            params.clone(),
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
            DuplexMode::StereoSplit,
            HandshakeStyle::ClassicV8V34,
            true,
            eps.tx_ch1,
            eps.rx_ch0,
            eps.aec_answerer,
            tx_b_r,
            None,
            None,
            ready,
            2,
            failed,
            params,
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
            let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params.clone(), false);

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
                DuplexMode::StereoSplit,
                HandshakeStyle::Auto,
                true,
                eps.tx_ch0,
                eps.rx_ch1,
                eps.aec_caller,
                tx_a_r,
                None,
                None,
                ready.clone(),
                2,
                failed.clone(),
                params.clone(),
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
                DuplexMode::StereoSplit,
                HandshakeStyle::Auto,
                true,
                eps.tx_ch1,
                eps.rx_ch0,
                eps.aec_answerer,
                tx_b_r,
                None,
                None,
                ready,
                2,
                failed,
                params,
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

    /// Real-time 48 kHz mono acoustic room simulator modeling two separate devices with speakers + mics:
    /// each device's mic receives `100%` of its own speaker (`echo_delay_ms` OS/room latency) PLUS
    /// attenuated remote speaker audio (`remote_gain`, e.g. `-18 dB`) PLUS ambient room noise.
    fn spawn_acoustic_room_sim(
        echo_delay_ms: usize,
        remote_gain: f32,
        noise_sigma: f32,
        rx_agc: bool,
        stop: Arc<AtomicBool>,
    ) -> (JoinHandle<()>, crate::audio::AudioEndpoints) {
        use crate::audio::{allocate_ring_pairs, SoftAgc};
        use rand::rngs::StdRng;
        use rand::{Rng, SeedableRng};
        use std::collections::VecDeque;

        let (eps, mut tx_a_c, mut tx_b_c, mut rx_b_p, mut rx_a_p) = allocate_ring_pairs();
        let handle = thread::Builder::new()
            .name("acoustic-room-sim".to_string())
            .spawn(move || {
                let echo_delay = (echo_delay_ms * 48).max(1);
                let air_delay = 20 * 48; // 20 ms air propagation + capture latency
                let mut dl_a_echo = VecDeque::from(vec![0.0f32; echo_delay]);
                let mut dl_b_echo = VecDeque::from(vec![0.0f32; echo_delay]);
                let mut dl_a_air = VecDeque::from(vec![0.0f32; air_delay]);
                let mut dl_b_air = VecDeque::from(vec![0.0f32; air_delay]);
                let mut agc_a = SoftAgc::default();
                let mut agc_b = SoftAgc::default();
                let mut rng = StdRng::seed_from_u64(0xAC05_71C0);

                const BLOCK: usize = 240;
                let block_dur = Duration::from_micros(5_000);
                let mut next_tick = Instant::now();

                while !stop.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    if now < next_tick {
                        thread::sleep(next_tick - now);
                    }
                    next_tick += block_dur;
                    if next_tick + Duration::from_millis(40) < Instant::now() {
                        next_tick = Instant::now();
                    }

                    for _ in 0..BLOCK {
                        let sa = tx_a_c.try_pop().unwrap_or(0.0);
                        let sb = tx_b_c.try_pop().unwrap_or(0.0);

                        dl_a_echo.push_back(sa);
                        dl_b_echo.push_back(sb);
                        dl_a_air.push_back(sa);
                        dl_b_air.push_back(sb);

                        let echo_a = dl_a_echo.pop_front().unwrap_or(0.0);
                        let echo_b = dl_b_echo.pop_front().unwrap_or(0.0);
                        let air_a_to_b = dl_a_air.pop_front().unwrap_or(0.0);
                        let air_b_to_a = dl_b_air.pop_front().unwrap_or(0.0);

                        let n = if noise_sigma > 0.0 {
                            let u1 = rng.gen::<f32>().clamp(1e-7, 1.0);
                            let u2 = rng.gen::<f32>();
                            (-2.0 * u1.ln()).sqrt() * (std::f32::consts::TAU * u2).cos() * noise_sigma
                        } else {
                            0.0
                        };

                        // Device A mic hears 100% of its own speaker + attenuated Device B + noise.
                        let mic_a = (echo_a + remote_gain * air_b_to_a + n).clamp(-1.0, 1.0);
                        // Device B mic hears 100% of its own speaker + attenuated Device A + noise.
                        let mic_b = (echo_b + remote_gain * air_a_to_b - n).clamp(-1.0, 1.0);

                        let (out_a, _) = agc_a.process(mic_a, 1.0, rx_agc);
                        let (out_b, _) = agc_b.process(mic_b, 1.0, rx_agc);

                        // rx_ch1 feeds Caller (A), rx_ch0 feeds Answerer (B).
                        let _ = rx_a_p.try_push(out_a);
                        let _ = rx_b_p.try_push(out_b);
                    }
                }
            })
            .unwrap();
        (handle, eps)
    }

    #[test]
    fn acoustic_room_fdd_mono_v22bis_with_100pct_self_echo_and_weak_signal() {
        let stop = Arc::new(AtomicBool::new(false));
        // 80 ms self-echo at 0 dB, remote speaker at 0.14x (-17 dB), gentle room noise, soft AGC ON.
        let (room_h, eps) = spawn_acoustic_room_sim(80, 0.14, 0.0015, true, stop.clone());

        let params = LiveAudioParams::new(false, 0.0, 55.0, false);
        params.set_rx_agc(true);
        let ready = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let tel = SharedTelemetry::new(
            NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
            Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
        );
        tel.set_link_state(LinkState::Handshaking);

        let (tx_a_s, tx_a_r) = bounded(16);
        let (tx_b_s, tx_b_r) = bounded(16);

        let ha = spawn_node_lifecycle(
            "ac-fdd-a",
            false,
            NodeRole::Caller,
            1,
            "B->A",
            ModemPreset::V22bis,
            DuplexMode::FddMono,
            HandshakeStyle::Auto,
            false,
            eps.tx_ch0,
            eps.rx_ch1,
            eps.aec_caller,
            tx_a_r,
            None,
            None,
            ready.clone(),
            2,
            failed.clone(),
            params.clone(),
            tel.clone(),
            stop.clone(),
        );
        let hb = spawn_node_lifecycle(
            "ac-fdd-b",
            true,
            NodeRole::Answerer,
            0,
            "A->B",
            ModemPreset::V22bis,
            DuplexMode::FddMono,
            HandshakeStyle::Auto,
            false,
            eps.tx_ch1,
            eps.rx_ch0,
            eps.aec_answerer,
            tx_b_r,
            None,
            None,
            ready,
            2,
            failed,
            params,
            tel.clone(),
            stop.clone(),
        );

        let start = Instant::now();
        loop {
            let snap = tel.snapshot();
            if snap.link_state == LinkState::Online {
                break;
            }
            if snap.link_state == LinkState::NoCarrier || start.elapsed() > Duration::from_secs(12) {
                panic!("Acoustic FDD V.22bis handshake failed: {:?}", snap.logs);
            }
            thread::sleep(Duration::from_millis(50));
        }

        // Send simultaneous full-duplex frames through the shared mono acoustic room!
        tx_a_s
            .send(TxPacket {
                flags: FLAG_TEST,
                payload: b"HELLO-FROM-CALLER-A".to_vec(),
            })
            .unwrap();
        tx_b_s
            .send(TxPacket {
                flags: FLAG_TEST,
                payload: b"HELLO-FROM-ANSWERER-B".to_vec(),
            })
            .unwrap();

        let dstart = Instant::now();
        loop {
            let snap = tel.snapshot();
            let got_a_at_b = snap
                .packets
                .iter()
                .any(|p| p.direction == "A->B" && p.crc_ok && p.summary.contains("CALLER-A"));
            let got_b_at_a = snap
                .packets
                .iter()
                .any(|p| p.direction == "B->A" && p.crc_ok && p.summary.contains("ANSWERER-B"));
            if got_a_at_b && got_b_at_a {
                break;
            }
            if dstart.elapsed() > Duration::from_secs(4) {
                panic!("Acoustic FDD full-duplex data failed: {:?}", snap.packets);
            }
            thread::sleep(Duration::from_millis(40));
        }

        stop.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();
        let _ = room_h.join();

        let snap = tel.snapshot();
        assert_eq!(snap.node_a.crc_errors, 0);
        assert_eq!(snap.node_b.unwrap().crc_errors, 0);
    }

    #[test]
    fn acoustic_room_half_duplex_mono_v32_and_vx1_with_self_echo() {
        for preset in [ModemPreset::V32_9600, ModemPreset::Vx1HyperBand] {
            let stop = Arc::new(AtomicBool::new(false));
            // 80 ms 0 dB self-echo + 0.22x (-13 dB) remote speaker + ambient room noise.
            let (room_h, eps) = spawn_acoustic_room_sim(80, 0.22, 0.001, true, stop.clone());

            let params = LiveAudioParams::new(false, 0.0, 55.0, false);
            params.set_rx_agc(true);
            params.set_echo_blank_ms(220);

            let ready = Arc::new(AtomicUsize::new(0));
            let failed = Arc::new(AtomicBool::new(false));
            let tel = SharedTelemetry::new(
                NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
                Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
            );
            tel.set_link_state(LinkState::Handshaking);

            let (tx_a_s, tx_a_r) = bounded(16);
            let (tx_b_s, tx_b_r) = bounded(16);

            let ha = spawn_node_lifecycle(
                "ac-hd-a",
                false,
                NodeRole::Caller,
                1,
                "B->A",
                preset,
                DuplexMode::HalfDuplexMono,
                HandshakeStyle::Auto,
                false,
                eps.tx_ch0,
                eps.rx_ch1,
                eps.aec_caller,
                tx_a_r,
                None,
                None,
                ready.clone(),
                2,
                failed.clone(),
                params.clone(),
                tel.clone(),
                stop.clone(),
            );
            let hb = spawn_node_lifecycle(
                "ac-hd-b",
                true,
                NodeRole::Answerer,
                0,
                "A->B",
                preset,
                DuplexMode::HalfDuplexMono,
                HandshakeStyle::Auto,
                false,
                eps.tx_ch1,
                eps.rx_ch0,
                eps.aec_answerer,
                tx_b_r,
                None,
                None,
                ready,
                2,
                failed,
                params,
                tel.clone(),
                stop.clone(),
            );

            let start = Instant::now();
            loop {
                let snap = tel.snapshot();
                if snap.link_state == LinkState::Online {
                    break;
                }
                if snap.link_state == LinkState::NoCarrier
                    || start.elapsed() > Duration::from_secs(14)
                {
                    panic!(
                        "Acoustic Half-Duplex {:?} handshake failed: {:?}",
                        preset, snap.logs
                    );
                }
                thread::sleep(Duration::from_millis(50));
            }

            // First A -> B, verify B receives it and A NEVER demodulates its own echo!
            tx_a_s
                .send(TxPacket {
                    flags: FLAG_TEST,
                    payload: b"UNIQUE-FROM-A".to_vec(),
                })
                .unwrap();

            let d1 = Instant::now();
            loop {
                let snap = tel.snapshot();
                let b_got_a = snap
                    .packets
                    .iter()
                    .any(|p| p.direction == "A->B" && p.crc_ok && p.summary.contains("UNIQUE-FROM-A"));
                if b_got_a {
                    break;
                }
                if d1.elapsed() > Duration::from_secs(4) {
                    panic!("Half-Duplex {:?} A->B failed: {:?}", preset, snap.packets);
                }
                thread::sleep(Duration::from_millis(40));
            }

            // Wait for A's echo blanking tail to clear, then B -> A!
            thread::sleep(Duration::from_millis(260));
            tx_b_s
                .send(TxPacket {
                    flags: FLAG_TEST,
                    payload: b"UNIQUE-FROM-B".to_vec(),
                })
                .unwrap();

            let d2 = Instant::now();
            loop {
                let snap = tel.snapshot();
                let a_got_b = snap
                    .packets
                    .iter()
                    .any(|p| p.direction == "B->A" && p.crc_ok && p.summary.contains("UNIQUE-FROM-B"));
                if a_got_b {
                    break;
                }
                if d2.elapsed() > Duration::from_secs(4) {
                    panic!("Half-Duplex {:?} B->A failed: {:?}", preset, snap.packets);
                }
                thread::sleep(Duration::from_millis(40));
            }

            stop.store(true, Ordering::Relaxed);
            let _ = ha.join();
            let _ = hb.join();
            let _ = room_h.join();

            let snap = tel.snapshot();
            // Verify ZERO self-echo reception on either side!
            assert!(
                !snap
                    .packets
                    .iter()
                    .any(|p| p.direction == "B->A" && p.summary.contains("UNIQUE-FROM-A")),
                "Caller {:?} demodulated its OWN acoustic echo! {:?}",
                preset,
                snap.packets
            );
            assert!(
                !snap
                    .packets
                    .iter()
                    .any(|p| p.direction == "A->B" && p.summary.contains("UNIQUE-FROM-B")),
                "Answerer {:?} demodulated its OWN acoustic echo! {:?}",
                preset,
                snap.packets
            );
        }
    }

    #[test]
    fn duplex_mode_normalizes_cleanly_between_fdd_and_half_duplex() {
        for preset in [
            ModemPreset::Bell103,
            ModemPreset::V21,
            ModemPreset::V22,
            ModemPreset::V22bis,
        ] {
            assert_eq!(
                DuplexMode::HalfDuplexMono.normalize_for_preset(preset),
                DuplexMode::FddMono
            );
            assert!(DuplexMode::FddMono.is_supported_for(preset));
            assert!(!DuplexMode::HalfDuplexMono.is_supported_for(preset));
            assert!(DuplexMode::StereoSplit.is_supported_for(preset));
        }

        for preset in [
            ModemPreset::Bell202,
            ModemPreset::V32_4800,
            ModemPreset::V29_9600,
            ModemPreset::V32_9600,
            ModemPreset::Vx1HyperBand,
            ModemPreset::Vx2HyperOfdm,
        ] {
            assert_eq!(
                DuplexMode::FddMono.normalize_for_preset(preset),
                DuplexMode::HalfDuplexMono
            );
            assert!(DuplexMode::HalfDuplexMono.is_supported_for(preset));
            assert!(!DuplexMode::FddMono.is_supported_for(preset));
            assert!(DuplexMode::StereoSplit.is_supported_for(preset));
        }
    }

    #[test]
    fn mono_loopback_handshakes_and_immediate_ping_replies_succeed() {
        // Test every mono preset in its normalized mono mode:
        // - FDD-capable presets (Bell 103, V.21, V.22bis) -> true full-duplex FddMono
        // - Single-band presets (Bell 202, V.29, V.X1)    -> echo-blanked HalfDuplexMono
        // Importantly, Node B sends its reply with ZERO sleep (< 1 ms, just like the OS kernel
        // ICMP Echo Reply on utun!), directly testing that Half-Duplex turnaround & post-TX yield
        // prevent the reply from being swallowed by Node A's post-TX echo-blanking window.
        let cases: &[(ModemPreset, DuplexMode, usize, usize)] = &[
            (ModemPreset::V29_9600, DuplexMode::HalfDuplexMono, 3, 84),
            (ModemPreset::Bell202, DuplexMode::HalfDuplexMono, 2, 64),
            (ModemPreset::Vx1HyperBand, DuplexMode::HalfDuplexMono, 3, 84),
            (ModemPreset::Vx2HyperOfdm, DuplexMode::HalfDuplexMono, 3, 84),
            (ModemPreset::Bell103, DuplexMode::FddMono, 1, 20),
            (ModemPreset::V21, DuplexMode::FddMono, 1, 20),
            (ModemPreset::V22bis, DuplexMode::FddMono, 2, 64),
        ];

        for &(preset, duplex, rounds, pkt_len) in cases {
            assert_eq!(duplex.normalize_for_preset(preset), duplex);
            let params = LiveAudioParams::new(false, 0.0, 55.0, false);
            params.set_echo_blank_ms(260);
            let (vw, eps) = start_virtual_wire(duplex, params.clone(), false);

            let stop = Arc::new(AtomicBool::new(false));
            let ready = Arc::new(AtomicUsize::new(0));
            let failed = Arc::new(AtomicBool::new(false));
            let tel = SharedTelemetry::new(
                NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
                Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
            );
            tel.set_link_state(LinkState::Handshaking);

            let (tx_a_s, tx_a_r) = bounded(16);
            let (tx_b_s, tx_b_r) = bounded(16);

            let ha = spawn_node_lifecycle(
                "mono-lb-a",
                false,
                NodeRole::Caller,
                1,
                "B->A",
                preset,
                duplex,
                HandshakeStyle::Auto,
                true,
                eps.tx_ch0,
                eps.rx_ch1,
                eps.aec_caller,
                tx_a_r,
                None,
                None,
                ready.clone(),
                2,
                failed.clone(),
                params.clone(),
                tel.clone(),
                stop.clone(),
            );
            let hb = spawn_node_lifecycle(
                "mono-lb-b",
                true,
                NodeRole::Answerer,
                0,
                "A->B",
                preset,
                duplex,
                HandshakeStyle::Auto,
                true,
                eps.tx_ch1,
                eps.rx_ch0,
                eps.aec_answerer,
                tx_b_r,
                None,
                None,
                ready,
                2,
                failed,
                params,
                tel.clone(),
                stop.clone(),
            );

            let start = Instant::now();
            loop {
                let snap = tel.snapshot();
                if snap.link_state == LinkState::Online {
                    break;
                }
                if snap.link_state == LinkState::NoCarrier
                    || start.elapsed() > Duration::from_secs(14)
                {
                    panic!(
                        "Mono {:?} ({:?}) handshake failed: {:?}",
                        preset, duplex, snap.logs
                    );
                }
                thread::sleep(Duration::from_millis(40));
            }

            // Simulate live kernel ping-pong: Node A sends ICMP-sized REQ, and the instant
            // Node B decodes it (< 5 ms poll, ZERO turnaround sleep), Node B queues RPL!
            for seq in 0..rounds {
                let req_tag = format!("PING-REQ-{}", seq);
                let mut req_payload = req_tag.as_bytes().to_vec();
                req_payload.resize(pkt_len.max(req_payload.len()), b'A');
                tx_a_s
                    .send(TxPacket {
                        flags: FLAG_TEST,
                        payload: req_payload,
                    })
                    .unwrap();

                // Wait for Node B to receive REQ, then IMMEDIATELY send RPL (zero sleep!).
                let d_req = Instant::now();
                loop {
                    let snap = tel.snapshot();
                    if snap
                        .packets
                        .iter()
                        .any(|p| p.direction == "A->B" && p.crc_ok && p.summary.contains(&req_tag))
                    {
                        break;
                    }
                    if d_req.elapsed() > Duration::from_secs(6) {
                        panic!(
                            "Mono {:?} ({:?}) seq {} A->B timed out: {:?}",
                            preset, duplex, seq, snap.packets
                        );
                    }
                    thread::sleep(Duration::from_millis(5));
                }

                let rpl_tag = format!("PING-RPL-{}", seq);
                let mut rpl_payload = rpl_tag.as_bytes().to_vec();
                rpl_payload.resize(pkt_len.max(rpl_payload.len()), b'B');
                tx_b_s
                    .send(TxPacket {
                        flags: FLAG_TEST,
                        payload: rpl_payload,
                    })
                    .unwrap();

                // On V.29 Half-Duplex seq 0, ALSO enqueue a back-to-back A->B packet right away
                // to prove Node A's post-TX yield lets Node B's reply through instead of starving it!
                let queued_extra = preset == ModemPreset::V29_9600 && seq == 0;
                if queued_extra {
                    tx_a_s
                        .send(TxPacket {
                            flags: FLAG_TEST,
                            payload: b"BACKLOG-PING-A".to_vec(),
                        })
                        .unwrap();
                }

                let d_rpl = Instant::now();
                loop {
                    let snap = tel.snapshot();
                    let got_rpl = snap
                        .packets
                        .iter()
                        .any(|p| p.direction == "B->A" && p.crc_ok && p.summary.contains(&rpl_tag));
                    let got_extra = !queued_extra
                        || snap.packets.iter().any(|p| {
                            p.direction == "A->B"
                                && p.crc_ok
                                && p.summary.contains("BACKLOG-PING-A")
                        });
                    if got_rpl && got_extra {
                        break;
                    }
                    if d_rpl.elapsed() > Duration::from_secs(6) {
                        panic!(
                            "Mono {:?} ({:?}) seq {} B->A reply timed out: {:?}",
                            preset, duplex, seq, snap.packets
                        );
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            }

            let snap = tel.snapshot();
            assert_eq!(
                snap.node_a.crc_errors, 0,
                "Mono {:?} ({:?}) had Caller CRC errors: {:?}",
                preset, duplex, snap.packets
            );
            assert_eq!(
                snap.node_b.as_ref().unwrap().crc_errors,
                0,
                "Mono {:?} ({:?}) had Answerer CRC errors: {:?}",
                preset, duplex, snap.packets
            );

            stop.store(true, Ordering::Relaxed);
            let _ = ha.join();
            let _ = hb.join();
            drop(vw);
        }
    }

    #[test]
    fn live_vx2_handshake_negotiates_1024qam_256qam_and_pstn_fallback() {
        // Test live 2-way V.X2-HS v2.0 wideband OFDM sounder + QPSK-OFDM negotiation + 1500B data!
        let scenarios: &[(&str, f32, bool, u8, u32)] = &[
            ("clean-48k-1024qam", 55.0, false, 10, 165_000),
            // Virtual Wire adds AWGN calibrated to 0.42 nominal RMS (while OFDM RMS is ~0.24, ~5 dB lower),
            // so Virtual Wire `snr_db = 36.0` gives ~31 dB effective OFDM SNR -> 256-QAM (`~125-135 kbps` net)!
            ("noisy-31db-256qam", 36.0, false, 8, 110_000),
            ("pstn-300-3400hz", 55.0, true, 6, 10_000),
        ];

        for &(name, vw_snr_db, pstn_on, min_qam_bits, min_net_bps) in scenarios {
            let params = LiveAudioParams::new(false, 0.0, vw_snr_db, pstn_on);
            let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params.clone(), false);

            let stop = Arc::new(AtomicBool::new(false));
            let ready = Arc::new(AtomicUsize::new(0));
            let failed = Arc::new(AtomicBool::new(false));
            let tel = SharedTelemetry::new(
                NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
                Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
            );
            tel.set_link_state(LinkState::Handshaking);

            let (tx_a_s, tx_a_r) = bounded(16);
            let (tx_b_s, tx_b_r) = bounded(16);

            let ha = spawn_node_lifecycle(
                "vx2-a",
                false,
                NodeRole::Caller,
                1,
                "B->A",
                ModemPreset::Vx2HyperOfdm,
                DuplexMode::StereoSplit,
                HandshakeStyle::Auto,
                true,
                eps.tx_ch0,
                eps.rx_ch1,
                eps.aec_caller,
                tx_a_r,
                None,
                None,
                ready.clone(),
                2,
                failed.clone(),
                params.clone(),
                tel.clone(),
                stop.clone(),
            );
            let hb = spawn_node_lifecycle(
                "vx2-b",
                true,
                NodeRole::Answerer,
                0,
                "A->B",
                ModemPreset::Vx2HyperOfdm,
                DuplexMode::StereoSplit,
                HandshakeStyle::Auto,
                true,
                eps.tx_ch1,
                eps.rx_ch0,
                eps.aec_answerer,
                tx_b_r,
                None,
                None,
                ready,
                2,
                failed,
                params,
                tel.clone(),
                stop.clone(),
            );

            let start = Instant::now();
            loop {
                let snap = tel.snapshot();
                if snap.link_state == LinkState::Online {
                    break;
                }
                if snap.link_state == LinkState::NoCarrier
                    || start.elapsed() > Duration::from_secs(12)
                {
                    panic!("V.X2 scenario '{}' handshake failed: {:?}", name, snap.logs);
                }
                thread::sleep(Duration::from_millis(40));
            }

            let snap_online = tel.snapshot();
            let prof = snap_online
                .negotiated_vx2_profile
                .expect("V.X2 profile should be locked");
            assert!(
                prof.dominant_bits_per_sc() >= min_qam_bits,
                "V.X2 '{}' negotiated {:?} (< {} b/sc), logs: {:?}",
                name,
                prof,
                min_qam_bits,
                snap_online.logs
            );
            assert!(
                prof.net_bitrate_bps() >= min_net_bps,
                "V.X2 '{}' net bitrate {} < {} bps ({:?})",
                name,
                prof.net_bitrate_bps(),
                min_net_bps,
                prof
            );
            if pstn_on {
                assert!(
                    prof.subband_bits[2..].iter().all(|&b| b == 0),
                    "V.X2 PSTN should shut off high subbands, got {:?}",
                    prof
                );
            }

            // Send full 1500B MTU IPv4-sized frames simultaneously in BOTH directions!
            let payload_ab: Vec<u8> = (0..1500).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
            let payload_ba: Vec<u8> = (0..1500).map(|i| ((i * 59 + 13) & 0xFF) as u8).collect();
            tx_a_s
                .send(TxPacket {
                    flags: FLAG_IPV4,
                    payload: payload_ab,
                })
                .unwrap();
            tx_b_s
                .send(TxPacket {
                    flags: FLAG_IPV4,
                    payload: payload_ba,
                })
                .unwrap();

            let data_deadline = Instant::now() + Duration::from_secs(6);
            loop {
                let snap = tel.snapshot();
                let ab_ok = snap
                    .packets
                    .iter()
                    .any(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 1500);
                let ba_ok = snap
                    .packets
                    .iter()
                    .any(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 1500);
                if ab_ok && ba_ok {
                    break;
                }
                if Instant::now() > data_deadline {
                    panic!(
                        "V.X2 '{}' ({:?}) 1500B data failed: {:?}",
                        name, prof, snap.packets
                    );
                }
                thread::sleep(Duration::from_millis(25));
            }

            let snap = tel.snapshot();
            assert_eq!(snap.node_a.crc_errors, 0, "V.X2 '{}' A CRC err", name);
            assert_eq!(
                snap.node_b.as_ref().unwrap().crc_errors,
                0,
                "V.X2 '{}' B CRC err",
                name
            );

            stop.store(true, Ordering::Relaxed);
            let _ = ha.join();
            let _ = hb.join();
            drop(vw);
        }
    }

    #[test]
    fn hw_loopback_probe_and_vx1_vs_vx2() {
        let (Ok(out_dev), Ok(in_dev)) = (
            std::env::var("MODEM_TUN_HW_OUT"),
            std::env::var("MODEM_TUN_HW_IN"),
        ) else {
            return;
        };

        use crate::dsp::handshake::{analyze_vx1_comb_samples, gen_vx1_wideband_comb};
        use crate::dsp::ofdm::{
            analyze_vx2_sounder, gen_vx2_sounder, OfdmDemodulator, OfdmModulator,
        };
        use crate::dsp::qam::{QamDemodulator, QamModulator, QamProfile};

        let params = LiveAudioParams::new(false, 0.0, 55.0, false);
        let (ca, mut eps) = start_coreaudio(
            Some(&out_dev),
            Some(&in_dev),
            DuplexMode::StereoSplit,
            true,
            params.clone(),
        )
        .expect("Failed to open hardware audio loopback");
        println!("HW Audio Opened: {}", ca.device_label);

        // Flush initial capture startup transient (300 ms).
        thread::sleep(Duration::from_millis(300));
        while eps.rx_ch0.try_pop().is_some() {}
        while eps.rx_ch1.try_pop().is_some() {}

        let stop = Arc::new(AtomicBool::new(false));

        // 1. Measure physical channel transfer function & SNR on Ch0 and Ch1 using V.X2 sounder
        //    (push both channels sequentially per chunk so neither channel stalls or shifts!).
        let sounder = gen_vx2_sounder();
        let mut tx_snd = vec![0.0f32; 4800];
        tx_snd.extend_from_slice(&sounder);
        tx_snd.extend(std::iter::repeat_n(0.0f32, 9600));
        push_samples_blocking(&mut eps.tx_ch0, &tx_snd, &stop);
        push_samples_blocking(&mut eps.tx_ch1, &tx_snd, &stop);
        thread::sleep(Duration::from_millis(750));

        let mut cap0 = Vec::new();
        let mut cap1 = Vec::new();
        while let Some(s) = eps.rx_ch0.try_pop() {
            cap0.push(s);
        }
        while let Some(s) = eps.rx_ch1.try_pop() {
            cap1.push(s);
        }
        let mut rec_vx2 = Vx2Profile::turbo_48k_1024qam();
        for (ch, cap) in [(0usize, &cap0), (1usize, &cap1)] {
            let peak = cap.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
            let rms = (cap.iter().map(|s| s * s).sum::<f32>() / cap.len().max(1) as f32).sqrt();
            // Also find where peak energy starts in `cap` to check delay/truncation!
            let peak_idx = cap
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.abs().partial_cmp(&b.1.abs()).unwrap())
                .map(|(i, _)| i)
                .unwrap_or(0);
            if let Some(probe) = analyze_vx2_sounder(cap) {
                let rec = probe.recommended_profile();
                if ch == 0 {
                    rec_vx2 = rec;
                }
                println!(
                    "CH{} Sounder: len={} peak={:.3}@{} rms={:.3} overall_snr={:.1}dB fmax={:.1}kHz -> {} (bits={:?} cp={})",
                    ch,
                    cap.len(),
                    peak,
                    peak_idx,
                    rms,
                    probe.overall_snr_db,
                    probe.fmax_hz / 1000.0,
                    rec.label(),
                    rec.subband_bits,
                    rec.cp_len,
                );
                println!(
                    "  SB0..SB7 SNR(dB):   {:?}",
                    probe.subband_snr_db.map(|v| (v * 10.0).round() / 10.0)
                );
                println!(
                    "  SB0..SB7 Atten(dB): {:?}",
                    probe.subband_atten_db.map(|v| (v * 10.0).round() / 10.0)
                );
            } else {
                println!(
                    "CH{} Sounder NOT DETECTED (samples={}, peak={:.4}@{}, rms={:.4})",
                    ch,
                    cap.len(),
                    peak,
                    peak_idx,
                    rms
                );
            }
        }

        // 1b. Measure V.X1 wideband comb probe on CH0 & CH1!
        while eps.rx_ch0.try_pop().is_some() {}
        while eps.rx_ch1.try_pop().is_some() {}
        let mut tx_comb = vec![0.0f32; 2400];
        tx_comb.extend_from_slice(&gen_vx1_wideband_comb(0.45));
        tx_comb.extend(std::iter::repeat_n(0.0f32, 4800));
        push_samples_blocking(&mut eps.tx_ch0, &tx_comb, &stop);
        push_samples_blocking(&mut eps.tx_ch1, &tx_comb, &stop);
        thread::sleep(Duration::from_millis(850));
        let mut comb0 = Vec::new();
        let mut comb1 = Vec::new();
        while let Some(s) = eps.rx_ch0.try_pop() {
            comb0.push(s);
        }
        while let Some(s) = eps.rx_ch1.try_pop() {
            comb1.push(s);
        }
        for (ch, buf) in [(0usize, &comb0), (1usize, &comb1)] {
            if let Some(p) = analyze_vx1_comb_samples(buf) {
                println!(
                    "CH{} VX1-Comb: overall={:.1}dB [L:{:.1} M:{:.1} U:{:.1} X:{:.1}] fmax={:.1}kHz -> {:?}",
                    ch,
                    p.overall_snr_db,
                    p.snr_low_db,
                    p.snr_mid_db,
                    p.snr_upper_db,
                    p.snr_ultra_db,
                    p.fmax_hz / 1000.0,
                    p.recommended_tier(),
                );
            } else {
                println!("CH{} VX1-Comb NOT DETECTED (len={})", ch, buf.len());
            }
        }

        // 1c. Measure exact channel impulse response h[n] via a known MLS/Golay-like PRBS pulse!
        while eps.rx_ch0.try_pop().is_some() {}
        while eps.rx_ch1.try_pop().is_some() {}
        let prbs_len = 4096usize;
        let mut prbs = vec![0.0f32; prbs_len];
        let mut lfsr = 0xACE1u32;
        for s in &mut prbs {
            let bit = ((lfsr >> 0) ^ (lfsr >> 2) ^ (lfsr >> 3) ^ (lfsr >> 5)) & 1;
            lfsr = (lfsr >> 1) | (bit << 15);
            *s = if bit == 1 { 0.35 } else { -0.35 };
        }
        let mut tx_prbs = vec![0.0f32; 2400];
        tx_prbs.extend_from_slice(&prbs);
        tx_prbs.extend_from_slice(&prbs); // repeat twice for exact circular deconvolution!
        tx_prbs.extend(std::iter::repeat_n(0.0f32, 4800));
        push_samples_blocking(&mut eps.tx_ch0, &tx_prbs, &stop);
        push_samples_blocking(&mut eps.tx_ch1, &tx_prbs, &stop);
        thread::sleep(Duration::from_millis(550));
        let mut pr0 = Vec::new();
        let mut pr1 = Vec::new();
        while let Some(s) = eps.rx_ch0.try_pop() {
            pr0.push(s);
        }
        while let Some(s) = eps.rx_ch1.try_pop() {
            pr1.push(s);
        }
        for (ch, buf) in [(0usize, &pr0), (1usize, &pr1)] {
            if buf.len() > prbs_len + 400 {
                // Find peak cross-correlation lag of `prbs` inside `buf`.
                let mut best_lag = 0usize;
                let mut best_val = 0.0f32;
                let search_end = (buf.len() - prbs_len).min(12_000);
                for lag in 0..search_end {
                    let mut acc = 0.0f32;
                    for k in 0..512 {
                        acc += buf[lag + k] * prbs[k];
                    }
                    if acc.abs() > best_val {
                        best_val = acc.abs();
                        best_lag = lag;
                    }
                }
                // Compute full 4096-tap impulse response around `best_lag` (-48..+96 samples).
                let mut h = Vec::new();
                let mut h_max = 1e-9f32;
                for off in -48isize..=96 {
                    let base = (best_lag as isize + off).max(0) as usize;
                    if base + prbs_len <= buf.len() {
                        let mut acc = 0.0f32;
                        for k in 0..prbs_len {
                            acc += buf[base + k] * prbs[k];
                        }
                        let v = acc / (prbs_len as f32 * 0.35 * 0.35);
                        h_max = h_max.max(v.abs());
                        h.push((off, v));
                    }
                }
                let total_e: f32 = h.iter().map(|(_, v)| v * v).sum::<f32>().max(1e-9);
                let mut e_pm12 = 0.0f32;
                let mut e_pm24 = 0.0f32;
                let mut e_pm48 = 0.0f32;
                let mut peak_sign = 1.0f32;
                let mut sig_taps = Vec::new();
                for &(off, v) in &h {
                    if off == 0 {
                        peak_sign = if v >= 0.0 { 1.0 } else { -1.0 };
                    }
                    if off.abs() <= 12 {
                        e_pm12 += v * v;
                    }
                    if off.abs() <= 24 {
                        e_pm24 += v * v;
                    }
                    if off.abs() <= 48 {
                        e_pm48 += v * v;
                    }
                    if v.abs() > h_max * 0.06 {
                        sig_taps.push((off, (v / h_max * 100.0).round() as i32));
                    }
                }
                println!(
                    "CH{} IR: lag={} peak_gain={:.3} sign={:+.0} E(±12)={:.1}% E(±24)={:.1}% E(±48)={:.1}%",
                    ch,
                    best_lag,
                    h_max,
                    peak_sign,
                    e_pm12 / total_e * 100.0,
                    e_pm24 / total_e * 100.0,
                    e_pm48 / total_e * 100.0,
                );
                println!("  CH{} IR taps (>6% peak, off:pct): {:?}", ch, sig_taps);
            }
        }

        // 2. Test V.X1 tiers (T4 80k, T3 60k, T2 32k, T1 16k) with per-ring radial bias & spread!
        let payload: Vec<u8> = (0..576).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
        let test_tiers = [
            ("VX1-T4-80k", Vx1Tier::T4Turbo80k),
            ("VX1-T3-60k", Vx1Tier::T3HiFi60k),
            ("VX1-T2-32k", Vx1Tier::T2Wide32k),
            ("VX1-T1-16k", Vx1Tier::T1Robust16k),
        ];

        for (name, tier) in test_tiers {
            while eps.rx_ch0.try_pop().is_some() {}
            while eps.rx_ch1.try_pop().is_some() {}
            let prof = QamProfile::for_vx1_tier(tier);
            let mut tx0 = QamModulator::new(prof.clone());
            let mut rx0 = QamDemodulator::new(prof.clone());
            let mut rx1 = QamDemodulator::new(prof);

            let mut wave = vec![0.0f32; 2400];
            for _ in 0..5 {
                wave.extend_from_slice(&tx0.modulate_frame(FLAG_IPV4, &payload));
                wave.extend(std::iter::repeat_n(0.0f32, 2400));
            }
            wave.extend(std::iter::repeat_n(0.0f32, 4800));
            let dur_ms = (wave.len() as u64 * 1000) / 48_000 + 350;
            push_samples_blocking(&mut eps.tx_ch0, &wave, &stop);
            push_samples_blocking(&mut eps.tx_ch1, &wave, &stop);
            thread::sleep(Duration::from_millis(dur_ms));

            let mut r0 = Vec::new();
            let mut r1 = Vec::new();
            while let Some(s) = eps.rx_ch0.try_pop() {
                r0.push(s);
            }
            while let Some(s) = eps.rx_ch1.try_pop() {
                r1.push(s);
            }

            for (ch, rx_buf, demod) in [(0, &r0, &mut rx0), (1, &r1, &mut rx1)] {
                let mut ok = 0usize;
                let mut bad = 0usize;
                let mut hdr_err = 0u64;
                let mut locks = 0u64;
                let mut all_evms = Vec::new();
                let mut pts_all = Vec::new();
                for chnk in rx_buf.chunks(256) {
                    let o = demod.process_samples(chnk);
                    hdr_err += o.new_header_errors;
                    locks += o.new_sync_locks;
                    for pt in o.constellation_points {
                        all_evms.push(pt.evm);
                        pts_all.push(pt);
                    }
                    for f in o.frames {
                        if f.crc_ok && f.payload == payload {
                            ok += 1;
                        } else {
                            bad += 1;
                        }
                    }
                }
                let mean_evm = if all_evms.is_empty() {
                    99.9
                } else {
                    all_evms.iter().sum::<f32>() / all_evms.len() as f32
                };
                let max_evm = all_evms.iter().copied().fold(0.0f32, f32::max);
                let head_evm = if all_evms.len() >= 60 {
                    all_evms[..30].iter().sum::<f32>() / 30.0
                } else {
                    mean_evm
                };
                let tail_evm = if all_evms.len() >= 60 {
                    all_evms[all_evms.len() - 30..].iter().sum::<f32>() / 30.0
                } else {
                    mean_evm
                };
                let rx_peak = rx_buf.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
                println!(
                    "CH{} {:<12}: ok={}/5 bad={} hdr_err={} locks={} rx_pk={:.3} | evm_mean={:.1}% head={:.1}% tail={:.1}% max={:.1}% (pts={})",
                    ch,
                    name,
                    ok,
                    bad,
                    hdr_err,
                    locks,
                    rx_peak,
                    mean_evm * 100.0,
                    head_evm * 100.0,
                    tail_evm * 100.0,
                    max_evm * 100.0,
                    all_evms.len()
                );
                // For 32-Cross QAM, check radial compression: compare mean radius of outer points vs inner!
                if matches!(tier, Vx1Tier::T4Turbo80k | Vx1Tier::T3HiFi60k) && pts_all.len() > 100 {
                    let mut inner_evm = 0.0f32;
                    let mut inner_n = 0usize;
                    let mut outer_evm = 0.0f32;
                    let mut outer_n = 0usize;
                    let mut outer_r_sum = 0.0f32;
                    let mut bad_pts = 0usize;
                    for p in &pts_all {
                        let r = (p.x / 0.86).hypot(p.y / 0.86);
                        if p.evm > 0.45 {
                            bad_pts += 1;
                        }
                        if r < 0.55 {
                            inner_evm += p.evm;
                            inner_n += 1;
                        } else if r > 0.82 {
                            outer_evm += p.evm;
                            outer_r_sum += r;
                            outer_n += 1;
                        }
                    }
                    println!(
                        "   -> inner_evm={:.1}% (n={}) | outer_evm={:.1}% outer_r_avg={:.3} (ideal ~0.94, n={}) | evm>45%: {}/{}",
                        inner_evm / inner_n.max(1) as f32 * 100.0,
                        inner_n,
                        outer_evm / outer_n.max(1) as f32 * 100.0,
                        outer_r_sum / outer_n.max(1) as f32,
                        outer_n,
                        bad_pts,
                        pts_all.len()
                    );
                }
            }
        }

        // 3. Test V.X2 using the ACTUAL negotiated profile (`rec_vx2`) on the exact same hardware!
        while eps.rx_ch0.try_pop().is_some() {}
        while eps.rx_ch1.try_pop().is_some() {}
        let mut tx_v2 = OfdmModulator::new(rec_vx2);
        let mut rx_v2_0 = OfdmDemodulator::new(rec_vx2);
        let mut rx_v2_1 = OfdmDemodulator::new(rec_vx2);
        let mut wave2 = vec![0.0f32; 2400];
        for _ in 0..5 {
            wave2.extend_from_slice(&tx_v2.modulate_frame(FLAG_IPV4, &payload));
            wave2.extend(std::iter::repeat_n(0.0f32, 2400));
        }
        wave2.extend(std::iter::repeat_n(0.0f32, 4800));
        let dur_ms = (wave2.len() as u64 * 1000) / 48_000 + 350;
        push_samples_blocking(&mut eps.tx_ch0, &wave2, &stop);
        push_samples_blocking(&mut eps.tx_ch1, &wave2, &stop);
        thread::sleep(Duration::from_millis(dur_ms));
        let mut r0 = Vec::new();
        let mut r1 = Vec::new();
        while let Some(s) = eps.rx_ch0.try_pop() {
            r0.push(s);
        }
        while let Some(s) = eps.rx_ch1.try_pop() {
            r1.push(s);
        }
        for (ch, rx_buf, demod) in [(0, &r0, &mut rx_v2_0), (1, &r1, &mut rx_v2_1)] {
            let mut ok = 0usize;
            let mut bad = 0usize;
            let mut evm_sum = 0.0f32;
            let mut evm_cnt = 0usize;
            for chnk in rx_buf.chunks(256) {
                let o = demod.process_samples(chnk);
                for pt in o.constellation_points {
                    evm_sum += pt.evm;
                    evm_cnt += 1;
                }
                for f in o.frames {
                    if f.crc_ok && f.payload == payload {
                        ok += 1;
                    } else {
                        bad += 1;
                    }
                }
            }
            println!(
                "CH{} VX2-NEG({}) : ok={}/5 bad={} | evm_mean={:.1}% (pts={})",
                ch,
                rec_vx2.label(),
                ok,
                bad,
                (evm_sum / evm_cnt.max(1) as f32) * 100.0,
                evm_cnt
            );
        }

        // 4. Sustained 20 x 576B burst test on VX1-T4-80k & VX1-T3-60k (both raw and with SoftAgc ON!).
        for (agc_on, agc_tag) in [(false, "AGC=OFF"), (true, "AGC=ON ")] {
            params.set_rx_agc(agc_on);
            thread::sleep(Duration::from_millis(80));
            for (name, tier) in [
                ("VX1-T4-80k", Vx1Tier::T4Turbo80k),
                ("VX1-T3-60k", Vx1Tier::T3HiFi60k),
            ] {
                while eps.rx_ch0.try_pop().is_some() {}
                while eps.rx_ch1.try_pop().is_some() {}
                let prof = QamProfile::for_vx1_tier(tier);
                let mut tx0 = QamModulator::new(prof.clone());
                let mut rx0 = QamDemodulator::new(prof.clone());
                let mut rx1 = QamDemodulator::new(prof);

                let mut wave = vec![0.0f32; 2400];
                for k in 0..20usize {
                    let pkt: Vec<u8> = (0..576)
                        .map(|i| ((i * 37 + k * 53 + 11) & 0xFF) as u8)
                        .collect();
                    wave.extend_from_slice(&tx0.modulate_frame(FLAG_IPV4, &pkt));
                    wave.extend(std::iter::repeat_n(0.0f32, 960));
                }
                wave.extend(std::iter::repeat_n(0.0f32, 4800));
                let dur_ms = (wave.len() as u64 * 1000) / 48_000 + 350;
                // Push interleaved chunks into both channels so neither ringbuf fills up!
                let mut idx = 0usize;
                let mut r0 = Vec::new();
                let mut r1 = Vec::new();
                while idx < wave.len() {
                    let end = (idx + 512).min(wave.len());
                    push_samples_blocking(&mut eps.tx_ch0, &wave[idx..end], &stop);
                    push_samples_blocking(&mut eps.tx_ch1, &wave[idx..end], &stop);
                    while let Some(s) = eps.rx_ch0.try_pop() {
                        r0.push(s);
                    }
                    while let Some(s) = eps.rx_ch1.try_pop() {
                        r1.push(s);
                    }
                    idx = end;
                }
                let deadline = Instant::now() + Duration::from_millis(dur_ms + 300);
                while Instant::now() < deadline {
                    while let Some(s) = eps.rx_ch0.try_pop() {
                        r0.push(s);
                    }
                    while let Some(s) = eps.rx_ch1.try_pop() {
                        r1.push(s);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                for (ch, rx_buf, demod) in [(0, &r0, &mut rx0), (1, &r1, &mut rx1)] {
                    let mut ok = 0usize;
                    let mut bad = 0usize;
                    let mut hdr_err = 0u64;
                    let mut evm_sum = 0.0f32;
                    let mut evm_max = 0.0f32;
                    let mut evm_cnt = 0usize;
                    for chnk in rx_buf.chunks(256) {
                        let o = demod.process_samples(chnk);
                        hdr_err += o.new_header_errors;
                        for pt in o.constellation_points {
                            evm_sum += pt.evm;
                            evm_max = evm_max.max(pt.evm);
                            evm_cnt += 1;
                        }
                        for f in o.frames {
                            if f.crc_ok {
                                ok += 1;
                            } else {
                                bad += 1;
                            }
                        }
                    }
                    println!(
                        "BURST20 [{}] CH{} {:<10}: ok={}/20 bad={} hdr_err={} | evm_mean={:.1}% max={:.1}%",
                        agc_tag,
                        ch,
                        name,
                        ok,
                        bad,
                        hdr_err,
                        (evm_sum / evm_cnt.max(1) as f32) * 100.0,
                        evm_max * 100.0,
                    );
                }
            }
        }
        params.set_rx_agc(false);

        // 5. Full live end-to-end V.X1-HS handshake + 10x576B bidirectional exchange via production engine!
        while eps.rx_ch0.try_pop().is_some() {}
        while eps.rx_ch1.try_pop().is_some() {}
        let tel = SharedTelemetry::new(
            NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
            Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
        );
        tel.set_link_state(LinkState::Handshaking);
        let ready = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let (tx_a_s, tx_a_r) = bounded(32);
        let (tx_b_s, tx_b_r) = bounded(32);

        let ha = spawn_node_lifecycle(
            "hw-vx1-a",
            false,
            NodeRole::Caller,
            1,
            "B->A",
            ModemPreset::Vx1HyperBand,
            DuplexMode::StereoSplit,
            HandshakeStyle::Auto,
            true,
            eps.tx_ch0,
            eps.rx_ch1,
            eps.aec_caller,
            tx_a_r,
            None,
            None,
            ready.clone(),
            2,
            failed.clone(),
            params.clone(),
            tel.clone(),
            stop.clone(),
        );
        let hb = spawn_node_lifecycle(
            "hw-vx1-b",
            true,
            NodeRole::Answerer,
            0,
            "A->B",
            ModemPreset::Vx1HyperBand,
            DuplexMode::StereoSplit,
            HandshakeStyle::Auto,
            true,
            eps.tx_ch1,
            eps.rx_ch0,
            eps.aec_answerer,
            tx_b_r,
            None,
            None,
            ready,
            2,
            failed,
            params,
            tel.clone(),
            stop.clone(),
        );

        let hs_deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let snap = tel.snapshot();
            if snap.link_state == LinkState::Online {
                break;
            }
            if snap.link_state == LinkState::NoCarrier || Instant::now() > hs_deadline {
                stop.store(true, Ordering::Relaxed);
                let _ = ha.join();
                let _ = hb.join();
                panic!(
                    "Live V.X1-HS handshake failed on hardware: state={:?} logs={:?}",
                    snap.link_state, snap.logs
                );
            }
            thread::sleep(Duration::from_millis(25));
        }
        let hs_snap = tel.snapshot();
        println!(
            "LIVE V.X1-HS ONLINE: tier={:?} A_snr={:?} B_snr={:?}",
            hs_snap.negotiated_vx1_tier,
            hs_snap.node_a.measured_snr_db,
            hs_snap.node_b.as_ref().and_then(|n| n.measured_snr_db),
        );

        // Pump 10 x 576B packets in BOTH directions simultaneously across the live hardware loopback!
        for k in 0..10usize {
            let pa: Vec<u8> = (0..576).map(|i| ((i + k * 13) & 0xFF) as u8).collect();
            let pb: Vec<u8> = (0..576)
                .map(|i| (255usize.wrapping_sub(i).wrapping_add(k * 29) & 0xFF) as u8)
                .collect();
            tx_a_s
                .send(TxPacket {
                    flags: FLAG_TEST,
                    payload: pa,
                })
                .unwrap();
            tx_b_s
                .send(TxPacket {
                    flags: FLAG_TEST,
                    payload: pb,
                })
                .unwrap();
        }
        let data_deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let snap = tel.snapshot();
            let ab_ok = snap
                .packets
                .iter()
                .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 576)
                .count();
            let ba_ok = snap
                .packets
                .iter()
                .filter(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 576)
                .count();
            if ab_ok >= 10 && ba_ok >= 10 {
                break;
            }
            if Instant::now() > data_deadline {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let final_snap = tel.snapshot();
        let ab_ok = final_snap
            .packets
            .iter()
            .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 576)
            .count();
        let ba_ok = final_snap
            .packets
            .iter()
            .filter(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 576)
            .count();
        let a_crc = final_snap.node_a.crc_errors;
        let b_crc = final_snap.node_b.as_ref().map(|n| n.crc_errors).unwrap_or(0);
        println!(
            "LIVE V.X1 FULL-DUPLEX ({:?}): A->B={}/10 (B_crc_err={}) | B->A={}/10 (A_crc_err={})",
            final_snap.negotiated_vx1_tier, ab_ok, b_crc, ba_ok, a_crc
        );
        stop.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();
        assert_eq!(ab_ok, 10, "A->B dropped packets on live hardware");
        assert_eq!(ba_ok, 10, "B->A dropped packets on live hardware");
        assert_eq!(a_crc, 0, "A CRC errors on live hardware");
        assert_eq!(b_crc, 0, "B CRC errors on live hardware");

        drop(ca);
    }

    #[test]
    fn v42_lapm_arq_recovers_forced_noise_corruption_and_compresses_text() {
        // End-to-end live test: inject a severe 0 dB noise burst during transmission on V.X1
        // so at least one physical frame gets corrupted (CRC-ERR), then restore SNR and verify
        // V.42 LAPM automatically retransmits & delivers 100% of all 6 compressible frames!
        let params = LiveAudioParams::new(false, 0.0, 55.0, false);
        let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params.clone(), false);

        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let tel = SharedTelemetry::new(
            NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
            Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
        );
        tel.set_link_state(LinkState::Online);
        tel.set_v42_mode(true, true);

        let (tx_a_s, tx_a_r) = bounded(16);
        let (_tx_b_s, tx_b_r) = bounded(16);

        let opts = LinkOptions {
            v42_enabled: true,
            v42bis_enabled: true,
            ..LinkOptions::default()
        };

        let ha = spawn_node_lifecycle_with_options(
            "v42-a",
            false,
            NodeRole::Caller,
            1,
            "B->A",
            ModemPreset::Vx1HyperBand,
            DuplexMode::StereoSplit,
            HandshakeStyle::Off,
            true,
            eps.tx_ch0,
            eps.rx_ch1,
            eps.aec_caller,
            tx_a_r,
            None,
            None,
            ready.clone(),
            2,
            failed.clone(),
            params.clone(),
            tel.clone(),
            stop.clone(),
            opts.clone(),
        );
        let hb = spawn_node_lifecycle_with_options(
            "v42-b",
            true,
            NodeRole::Answerer,
            0,
            "A->B",
            ModemPreset::Vx1HyperBand,
            DuplexMode::StereoSplit,
            HandshakeStyle::Off,
            true,
            eps.tx_ch1,
            eps.rx_ch0,
            eps.aec_answerer,
            tx_b_r,
            None,
            None,
            ready,
            2,
            failed,
            params.clone(),
            tel.clone(),
            stop.clone(),
            opts,
        );

        thread::sleep(Duration::from_millis(80));

        // Send 6 highly compressible 512B text frames; jam the line for 120 ms mid-burst!
        for k in 0..6usize {
            let mut text = format!("V.42-FRAME #{:02} ", k).into_bytes();
            while text.len() < 512 {
                text.extend_from_slice(b"MODEM-TUN V.42 LAPM + V.42bis COMPRESSION TEST ");
            }
            text.truncate(512);
            tx_a_s
                .send(TxPacket {
                    flags: FLAG_TEST,
                    payload: text,
                })
                .unwrap();
            if k == 1 {
                // Jam channel briefly to force a real physical CRC-ERR / lost frame!
                params.set_snr_db(0.0);
                thread::sleep(Duration::from_millis(120));
                params.set_snr_db(55.0);
            } else {
                thread::sleep(Duration::from_millis(35));
            }
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snap = tel.snapshot();
            let delivered = snap
                .packets
                .iter()
                .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 512)
                .count();
            if delivered >= 6 {
                break;
            }
            if Instant::now() > deadline {
                stop.store(true, Ordering::Relaxed);
                let _ = ha.join();
                let _ = hb.join();
                panic!(
                    "V.42 ARQ did not recover all 6 frames (got {}/6): retx={} crc_err={} pkts={:?}",
                    delivered,
                    snap.node_a.v42_retransmits,
                    snap.node_b.as_ref().unwrap().crc_errors,
                    snap.packets
                );
            }
            thread::sleep(Duration::from_millis(25));
        }

        let snap = tel.snapshot();
        let delivered = snap
            .packets
            .iter()
            .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 512)
            .count();
        let ratio = snap.node_a.compression_ratio();
        let retx = snap.node_a.v42_retransmits;
        println!(
            "V.42 ARQ + V.42bis E2E: delivered={}/6 retx={} crc_err={} comp_ratio={:.2}x",
            delivered,
            retx,
            snap.node_b.as_ref().unwrap().crc_errors,
            ratio
        );
        assert_eq!(delivered, 6, "all 6 frames must be delivered cleanly");
        assert!(retx >= 1, "expected at least 1 V.42 ARQ retransmission after 0 dB jam");
        assert!(
            ratio >= 2.0,
            "expected >=2.0x V.42bis compression ratio on text, got {:.2}x",
            ratio
        );

        stop.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();
        drop(vw);
    }

    #[test]
    fn vx2_dynamic_sra_steps_down_on_noise_and_recovers_to_1024qam() {
        // End-to-end V.X2 SRA test: start clean at 169.3k 1024-QAM -> drop SNR to 19 dB mid-call
        // -> verify automatic hitless step-down (with zero lost packets under V.42) -> restore SNR
        // to 48 dB -> verify automatic hitless step-up back to 1024-QAM!
        let params = LiveAudioParams::new(false, 0.0, 55.0, false);
        let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params.clone(), false);

        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let tel = SharedTelemetry::new(
            NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
            Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
        );
        tel.set_link_state(LinkState::Online);
        tel.set_negotiated_vx2_profile(Some(Vx2Profile::turbo_48k_1024qam()));
        tel.set_v42_mode(true, true);

        let (tx_a_s, tx_a_r) = bounded(32);
        let (_tx_b_s, tx_b_r) = bounded(32);

        let opts = LinkOptions {
            v42_enabled: true,
            v42bis_enabled: false, // keep uncompressed random payloads at steady wire size
            sra_enabled: true,
            ..LinkOptions::default()
        };

        let ha = spawn_node_lifecycle_with_options(
            "sra-a",
            false,
            NodeRole::Caller,
            1,
            "B->A",
            ModemPreset::Vx2HyperOfdm,
            DuplexMode::StereoSplit,
            HandshakeStyle::Off,
            true,
            eps.tx_ch0,
            eps.rx_ch1,
            eps.aec_caller,
            tx_a_r,
            None,
            None,
            ready.clone(),
            2,
            failed.clone(),
            params.clone(),
            tel.clone(),
            stop.clone(),
            opts.clone(),
        );
        let hb = spawn_node_lifecycle_with_options(
            "sra-b",
            true,
            NodeRole::Answerer,
            0,
            "A->B",
            ModemPreset::Vx2HyperOfdm,
            DuplexMode::StereoSplit,
            HandshakeStyle::Off,
            true,
            eps.tx_ch1,
            eps.rx_ch0,
            eps.aec_answerer,
            tx_b_r,
            None,
            None,
            ready,
            2,
            failed,
            params.clone(),
            tel.clone(),
            stop.clone(),
            opts,
        );

        thread::sleep(Duration::from_millis(80));
        let make_pkt = |k: usize| -> Vec<u8> {
            (0..320)
                .map(|i| ((i * 73 + k * 41 + 17) & 0xFF) as u8)
                .collect()
        };

        // Stage 1: Clean 1024-QAM baseline (2 frames).
        for k in 0..2 {
            tx_a_s
                .send(TxPacket {
                    flags: FLAG_TEST,
                    payload: make_pkt(k),
                })
                .unwrap();
            thread::sleep(Duration::from_millis(120));
        }
        let s1 = tel.snapshot();
        let bps_start = s1
            .node_a
            .tx_vx2_profile
            .unwrap_or_else(Vx2Profile::turbo_48k_1024qam)
            .net_bitrate_bps();
        assert!(bps_start >= 160_000, "should start at 1024-QAM, got {}", bps_start);

        // Stage 2: Drop line SNR to 19 dB mid-call! Pump frames so B measures the drop and sends SRA step-down!
        params.set_snr_db(19.0);
        let mut stepped_down_bps = bps_start;
        let down_deadline = Instant::now() + Duration::from_secs(6);
        let mut seq = 2usize;
        while Instant::now() < down_deadline {
            tx_a_s
                .send(TxPacket {
                    flags: FLAG_TEST,
                    payload: make_pkt(seq),
                })
                .unwrap();
            seq += 1;
            thread::sleep(Duration::from_millis(180));
            let snap = tel.snapshot();
            if let Some(p) = snap.node_a.tx_vx2_profile {
                if p.net_bitrate_bps() < 120_000 {
                    stepped_down_bps = p.net_bitrate_bps();
                    break;
                }
            }
        }
        assert!(
            stepped_down_bps < 120_000,
            "V.X2 SRA failed to step down under 19 dB SNR (stayed at {} bps, logs={:?})",
            stepped_down_bps,
            tel.snapshot().logs
        );

        // Stage 3: Restore clean SNR (55 dB) and verify SRA automatically steps UP back >= 150k!
        params.set_snr_db(55.0);
        let mut recovered_bps = stepped_down_bps;
        let up_deadline = Instant::now() + Duration::from_secs(7);
        while Instant::now() < up_deadline {
            tx_a_s
                .send(TxPacket {
                    flags: FLAG_TEST,
                    payload: make_pkt(seq),
                })
                .unwrap();
            seq += 1;
            thread::sleep(Duration::from_millis(220));
            let snap = tel.snapshot();
            if let Some(p) = snap.node_a.tx_vx2_profile {
                if p.net_bitrate_bps() >= 150_000 {
                    recovered_bps = p.net_bitrate_bps();
                    break;
                }
            }
        }
        let final_snap = tel.snapshot();
        println!(
            "V.X2 Dynamic SRA: start={}k -> noisy(19dB)={}k -> recovered={}k (switches={})",
            bps_start / 1000,
            stepped_down_bps / 1000,
            recovered_bps / 1000,
            final_snap.node_a.sra_switches
        );
        assert!(
            recovered_bps >= 150_000,
            "V.X2 SRA failed to climb back up after SNR recovered (got {} bps, logs={:?})",
            recovered_bps,
            final_snap.logs
        );
        assert!(final_snap.node_a.sra_switches >= 2);

        stop.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();
        drop(vw);
    }

    #[test]
    fn aec_full_duplex_mono_simultaneous_bidirectional_v32_vx1_vx2() {
        // Full-stack Virtual Wire test with realistic 22 ms reverberant room echo simulator ON:
        // proves true 2-wire simultaneous bidirectional full-duplex on ONE shared mono channel!
        let cases: &[(&str, ModemPreset, HandshakeStyle)] = &[
            ("V.32 9600", ModemPreset::V32_9600, HandshakeStyle::Off),
            ("V.X1 80k", ModemPreset::Vx1HyperBand, HandshakeStyle::Off),
            ("V.X2 HyperOFDM (Live HS+EC-TRN)", ModemPreset::Vx2HyperOfdm, HandshakeStyle::Auto),
        ];

        for &(label, preset, hs_style) in cases {
            let params = LiveAudioParams::new(false, 0.0, 42.0, false);
            params.set_room_echo_enabled(true);
            params.set_room_echo_delay_ms(22);

            let (vw, eps) =
                start_virtual_wire(DuplexMode::AecFullDuplexMono, params.clone(), false);

            let stop = Arc::new(AtomicBool::new(false));
            let ready = Arc::new(AtomicUsize::new(0));
            let failed = Arc::new(AtomicBool::new(false));
            let tel = SharedTelemetry::new(
                NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
                Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
            );
            tel.set_link_state(LinkState::Handshaking);
            tel.set_v42_mode(true, true);

            let (tx_a_s, tx_a_r) = bounded(32);
            let (tx_b_s, tx_b_r) = bounded(32);

            let opts = LinkOptions {
                v42_enabled: true,
                v42bis_enabled: false,
                sra_enabled: preset == ModemPreset::Vx2HyperOfdm,
                ..LinkOptions::default()
            };

            let ha = spawn_node_lifecycle_with_options(
                "aec-a",
                false,
                NodeRole::Caller,
                1,
                "B->A",
                preset,
                DuplexMode::AecFullDuplexMono,
                hs_style,
                true,
                eps.tx_ch0,
                eps.rx_ch1,
                eps.aec_caller,
                tx_a_r,
                None,
                None,
                ready.clone(),
                2,
                failed.clone(),
                params.clone(),
                tel.clone(),
                stop.clone(),
                opts.clone(),
            );
            let hb = spawn_node_lifecycle_with_options(
                "aec-b",
                true,
                NodeRole::Answerer,
                0,
                "A->B",
                preset,
                DuplexMode::AecFullDuplexMono,
                hs_style,
                true,
                eps.tx_ch1,
                eps.rx_ch0,
                eps.aec_answerer,
                tx_b_r,
                None,
                None,
                ready,
                2,
                failed,
                params.clone(),
                tel.clone(),
                stop.clone(),
                opts,
            );

            // Wait for Handshake + Alternating EC-TRN -> ONLINE!
            let online_deadline = Instant::now() + Duration::from_secs(12);
            while tel.snapshot().link_state != LinkState::Online {
                if Instant::now() > online_deadline {
                    stop.store(true, Ordering::Relaxed);
                    let _ = ha.join();
                    let _ = hb.join();
                    panic!(
                        "[{}] AEC 2-wire failed to reach ONLINE: state={:?} logs={:?}",
                        label,
                        tel.snapshot().link_state,
                        tel.snapshot().logs
                    );
                }
                thread::sleep(Duration::from_millis(25));
            }

            // Blast 3 frames in BOTH directions SIMULTANEOUSLY on the single mono channel!
            for k in 0..3usize {
                let pa: Vec<u8> = (0..220).map(|i| ((i * 29 + k * 17 + 5) & 0xFF) as u8).collect();
                let pb: Vec<u8> = (0..220).map(|i| ((i * 43 + k * 31 + 9) & 0xFF) as u8).collect();
                tx_a_s
                    .send(TxPacket {
                        flags: FLAG_TEST,
                        payload: pa,
                    })
                    .unwrap();
                tx_b_s
                    .send(TxPacket {
                        flags: FLAG_TEST,
                        payload: pb,
                    })
                    .unwrap();
                thread::sleep(Duration::from_millis(35));
            }

            let data_deadline = Instant::now() + Duration::from_secs(8);
            loop {
                let snap = tel.snapshot();
                let ab_ok = snap
                    .packets
                    .iter()
                    .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 220)
                    .count();
                let ba_ok = snap
                    .packets
                    .iter()
                    .filter(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 220)
                    .count();
                if ab_ok >= 3 && ba_ok >= 3 {
                    break;
                }
                if Instant::now() > data_deadline {
                    stop.store(true, Ordering::Relaxed);
                    let _ = ha.join();
                    let _ = hb.join();
                    panic!(
                        "[{}] Simultaneous 2-wire AEC FDX incomplete (A->B={}/3, B->A={}/3) ERLE=({:.1},{:.1})dB CRC=({},{}) HDR=({},{}) RETX=({},{}) pkts={:?} logs={:?}",
                        label,
                        ab_ok,
                        ba_ok,
                        snap.node_a.aec_erle_db,
                        snap.node_b.as_ref().unwrap().aec_erle_db,
                        snap.node_b.as_ref().unwrap().crc_errors,
                        snap.node_a.crc_errors,
                        snap.node_b.as_ref().unwrap().header_errors,
                        snap.node_a.header_errors,
                        snap.node_a.v42_retransmits,
                        snap.node_b.as_ref().unwrap().v42_retransmits,
                        snap.packets,
                        snap.logs
                    );
                }
                thread::sleep(Duration::from_millis(25));
            }

            let snap = tel.snapshot();
            let erle_a = snap.node_a.aec_erle_db;
            let erle_b = snap.node_b.as_ref().unwrap().aec_erle_db;
            let delay_a = snap.node_a.aec_delay_ms;
            let delay_b = snap.node_b.as_ref().unwrap().aec_delay_ms;
            println!(
                "AEC 2-Wire FDX E2E [{}] (22ms Room Echo): A(ERLE={:.1}dB D={:.1}ms) B(ERLE={:.1}dB D={:.1}ms) | A->B=3/3 B->A=3/3 CRC_ERR=({},{})",
                label,
                erle_a,
                delay_a,
                erle_b,
                delay_b,
                snap.node_b.as_ref().unwrap().crc_errors,
                snap.node_a.crc_errors
            );
            assert!(
                erle_a >= 28.0 && erle_b >= 28.0,
                "[{}] Expected >= 28 dB live ERLE on both nodes, got ({:.1}, {:.1}) dB",
                label,
                erle_a,
                erle_b
            );
            assert!(
                (delay_a - 21.0).abs() <= 2.5 && (delay_b - 21.0).abs() <= 2.5,
                "[{}] Expected ~21 ms bulk delay (22ms - 1ms precursor), got ({:.1}, {:.1}) ms",
                label,
                delay_a,
                delay_b
            );

            stop.store(true, Ordering::Relaxed);
            let _ = ha.join();
            let _ = hb.join();
            drop(vw);
        }
    }

    #[test]
    fn hw_aec_full_duplex_mono_and_vx2_sra_loopback() {
        let (Ok(out_dev), Ok(in_dev)) = (
            std::env::var("MODEM_TUN_HW_OUT"),
            std::env::var("MODEM_TUN_HW_IN"),
        ) else {
            return;
        };

        println!("=== LIVE HARDWARE TEST: OUT='{}' -> IN='{}' ===", out_dev, in_dev);

        // 1. Live Hardware 2-Wire AEC Full-Duplex Mono (`V.32 9600` & `V.X2 HyperOFDM`)!
        for &(label, preset, hs_style) in &[
            ("V.32 9600", ModemPreset::V32_9600, HandshakeStyle::Off),
            ("V.X2 HyperOFDM", ModemPreset::Vx2HyperOfdm, HandshakeStyle::Auto),
        ] {
            let params = LiveAudioParams::new(false, 0.0, 55.0, false);
            let (ca, eps) = start_coreaudio(
                Some(&out_dev),
                Some(&in_dev),
                DuplexMode::AecFullDuplexMono,
                true,
                params.clone(),
            )
            .expect("Failed to open hardware audio in AEC Mono mode");
            println!("[HW AEC {}] Opened: {}", label, ca.device_label);
            thread::sleep(Duration::from_millis(250));

            let stop = Arc::new(AtomicBool::new(false));
            let ready = Arc::new(AtomicUsize::new(0));
            let failed = Arc::new(AtomicBool::new(false));
            let tel = SharedTelemetry::new(
                NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
                Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
            );
            tel.set_link_state(LinkState::Handshaking);
            tel.set_v42_mode(true, true);

            let (tx_a_s, tx_a_r) = bounded(32);
            let (tx_b_s, tx_b_r) = bounded(32);
            let opts = LinkOptions {
                v42_enabled: true,
                v42bis_enabled: false,
                sra_enabled: preset == ModemPreset::Vx2HyperOfdm,
                ..LinkOptions::default()
            };

            let ha = spawn_node_lifecycle_with_options(
                "hw-aec-a",
                false,
                NodeRole::Caller,
                1,
                "B->A",
                preset,
                DuplexMode::AecFullDuplexMono,
                hs_style,
                true,
                eps.tx_ch0,
                eps.rx_ch1,
                eps.aec_caller,
                tx_a_r,
                None,
                None,
                ready.clone(),
                2,
                failed.clone(),
                params.clone(),
                tel.clone(),
                stop.clone(),
                opts.clone(),
            );
            let hb = spawn_node_lifecycle_with_options(
                "hw-aec-b",
                true,
                NodeRole::Answerer,
                0,
                "A->B",
                preset,
                DuplexMode::AecFullDuplexMono,
                hs_style,
                true,
                eps.tx_ch1,
                eps.rx_ch0,
                eps.aec_answerer,
                tx_b_r,
                None,
                None,
                ready,
                2,
                failed,
                params.clone(),
                tel.clone(),
                stop.clone(),
                opts,
            );

            let online_dl = Instant::now() + Duration::from_secs(14);
            while tel.snapshot().link_state != LinkState::Online && Instant::now() < online_dl {
                thread::sleep(Duration::from_millis(30));
            }
            let snap_trn = tel.snapshot();
            println!(
                "[HW AEC {}] Post EC-TRN: state={:?} A(ERLE={:.1}dB D={:.1}ms) B(ERLE={:.1}dB D={:.1}ms)",
                label,
                snap_trn.link_state,
                snap_trn.node_a.aec_erle_db,
                snap_trn.node_a.aec_delay_ms,
                snap_trn.node_b.as_ref().unwrap().aec_erle_db,
                snap_trn.node_b.as_ref().unwrap().aec_delay_ms
            );

            // Send 4 simultaneous bidirectional frames over real hardware mono cable!
            for k in 0..4usize {
                let pa: Vec<u8> = (0..180).map(|i| ((i * 19 + k * 23 + 3) & 0xFF) as u8).collect();
                let pb: Vec<u8> = (0..180).map(|i| ((i * 31 + k * 41 + 7) & 0xFF) as u8).collect();
                let _ = tx_a_s.send(TxPacket {
                    flags: FLAG_TEST,
                    payload: pa,
                });
                let _ = tx_b_s.send(TxPacket {
                    flags: FLAG_TEST,
                    payload: pb,
                });
                thread::sleep(Duration::from_millis(80));
            }

            let wait_dl = Instant::now() + Duration::from_secs(4);
            while Instant::now() < wait_dl {
                let s = tel.snapshot();
                let ab = s
                    .packets
                    .iter()
                    .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 180)
                    .count();
                let ba = s
                    .packets
                    .iter()
                    .filter(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 180)
                    .count();
                if ab >= 4 && ba >= 4 {
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }

            let s = tel.snapshot();
            let ab = s
                .packets
                .iter()
                .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 180)
                .count();
            let ba = s
                .packets
                .iter()
                .filter(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 180)
                .count();
            println!(
                "[HW AEC {}] Result: A->B={}/4 B->A={}/4 | EVM=({:.1}%,{:.1}%) | CRC_ERR=({},{}) | Retx=({},{}) | SRA=({},{})",
                label,
                ab,
                ba,
                s.node_b.as_ref().unwrap().evm_rms_percent,
                s.node_a.evm_rms_percent,
                s.node_b.as_ref().unwrap().crc_errors,
                s.node_a.crc_errors,
                s.node_a.v42_retransmits,
                s.node_b.as_ref().unwrap().v42_retransmits,
                s.node_a.sra_switches,
                s.node_b.as_ref().unwrap().sra_switches,
            );
            for line in &s.logs {
                if line.contains("AEC") || line.contains("SRA") || line.contains("ONLINE") {
                    println!("  LOG: {}", line);
                }
            }

            stop.store(true, Ordering::Relaxed);
            let _ = ha.join();
            let _ = hb.join();
            drop(ca);
            thread::sleep(Duration::from_millis(150));
        }

        // 2. Live Hardware Stereo Split V.X2 HyperOFDM + Live Handshake + Dynamic SRA!
        {
            let params = LiveAudioParams::new(false, 0.0, 55.0, false);
            let (ca, eps) = start_coreaudio(
                Some(&out_dev),
                Some(&in_dev),
                DuplexMode::StereoSplit,
                true,
                params.clone(),
            )
            .expect("Failed to open hardware stereo loopback");
            thread::sleep(Duration::from_millis(250));

            let stop = Arc::new(AtomicBool::new(false));
            let ready = Arc::new(AtomicUsize::new(0));
            let failed = Arc::new(AtomicBool::new(false));
            let tel = SharedTelemetry::new(
                NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
                Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
            );
            tel.set_link_state(LinkState::Handshaking);
            tel.set_v42_mode(true, true);

            let (tx_a_s, tx_a_r) = bounded(32);
            let (tx_b_s, tx_b_r) = bounded(32);
            let opts = LinkOptions {
                v42_enabled: true,
                v42bis_enabled: false,
                sra_enabled: true,
                ..LinkOptions::default()
            };

            let ha = spawn_node_lifecycle_with_options(
                "hw-sra-a",
                false,
                NodeRole::Caller,
                1,
                "B->A",
                ModemPreset::Vx2HyperOfdm,
                DuplexMode::StereoSplit,
                HandshakeStyle::Auto,
                true,
                eps.tx_ch0,
                eps.rx_ch1,
                None,
                tx_a_r,
                None,
                None,
                ready.clone(),
                2,
                failed.clone(),
                params.clone(),
                tel.clone(),
                stop.clone(),
                opts.clone(),
            );
            let hb = spawn_node_lifecycle_with_options(
                "hw-sra-b",
                true,
                NodeRole::Answerer,
                0,
                "A->B",
                ModemPreset::Vx2HyperOfdm,
                DuplexMode::StereoSplit,
                HandshakeStyle::Auto,
                true,
                eps.tx_ch1,
                eps.rx_ch0,
                None,
                tx_b_r,
                None,
                None,
                ready,
                2,
                failed,
                params.clone(),
                tel.clone(),
                stop.clone(),
                opts,
            );

            let dl = Instant::now() + Duration::from_secs(12);
            while tel.snapshot().link_state != LinkState::Online && Instant::now() < dl {
                thread::sleep(Duration::from_millis(30));
            }
            for k in 0..8usize {
                let pkt: Vec<u8> = (0..576).map(|i| ((i * 53 + k * 29 + 7) & 0xFF) as u8).collect();
                let _ = tx_a_s.send(TxPacket {
                    flags: FLAG_TEST,
                    payload: pkt.clone(),
                });
                let _ = tx_b_s.send(TxPacket {
                    flags: FLAG_TEST,
                    payload: pkt,
                });
                thread::sleep(Duration::from_millis(120));
            }
            let wait_sra_dl = Instant::now() + Duration::from_secs(5);
            while Instant::now() < wait_sra_dl {
                let s = tel.snapshot();
                let ab = s
                    .packets
                    .iter()
                    .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 576)
                    .count();
                let ba = s
                    .packets
                    .iter()
                    .filter(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 576)
                    .count();
                if ab >= 8 && ba >= 8 {
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
            let s = tel.snapshot();
            let ab = s
                .packets
                .iter()
                .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 576)
                .count();
            let ba = s
                .packets
                .iter()
                .filter(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 576)
                .count();
            println!(
                "[HW V.X2+SRA Stereo] state={:?} neg={:?} | A->B={}/8 B->A={}/8 | CRC_ERR=({},{}) | Retx=({},{}) | SRA=({},{}) | A_tx={:?} B_tx={:?}",
                s.link_state,
                s.negotiated_vx2_profile.map(|p| p.label()),
                ab,
                ba,
                s.node_b.as_ref().unwrap().crc_errors,
                s.node_a.crc_errors,
                s.node_a.v42_retransmits,
                s.node_b.as_ref().unwrap().v42_retransmits,
                s.node_a.sra_switches,
                s.node_b.as_ref().unwrap().sra_switches,
                s.node_a.tx_vx2_profile.map(|p| p.label()),
                s.node_b.as_ref().unwrap().tx_vx2_profile.map(|p| p.label()),
            );
            println!(
                "  SB0..SB7 Live SNR(A RX): {:?}",
                s.node_a.subband_snr_db.map(|v| (v * 10.0).round() / 10.0)
            );
            stop.store(true, Ordering::Relaxed);
            let _ = ha.join();
            let _ = hb.join();
            drop(ca);
        }
    }
}
