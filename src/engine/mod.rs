//! Modem runtime engine coordinating `utun` interfaces, real two-way over-audio handshaking,
//! CPFSK / QAM / OFDM TX/RX workers, audio backends, and live telemetry updates.

mod ec_trn;
mod lifecycle;
mod rx_worker;
mod tx_worker;

#[cfg(test)]
mod tests;

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use crossbeam_channel::{bounded, Sender};

use crate::audio::coreaudio::{list_audio_devices, start_coreaudio, AudioDeviceInventory};
use crate::audio::virtual_wire::start_virtual_wire;
use crate::audio::{ActiveAudioHandle, LiveAudioParams};
use crate::config::{
    AppConfig, DuplexMode, HandshakeStyle, ModemPreset, NodeRole, Vx1Tier, Vx2Profile,
};
use crate::dsp::framing::FLAG_TEST;
use crate::dsp::handshake::DIAL_NUMBER;
use crate::dsp::modem::{visual_spec_for_session, ModemVisualSpec};
use crate::net::nat::LoopbackNatRule;
use crate::net::utun::UtunDevice;
use crate::telemetry::{LinkState, NodeTelemetry, SharedTelemetry};

use self::lifecycle::{spawn_node_lifecycle_with_options, spawn_utun_reader};

/// Per-session link-layer options passed to node worker threads (Hayes S-registers + V.42/V.42bis).
#[derive(Clone, Debug)]
pub(crate) struct LinkOptions {
    pub(crate) dial_number: String,
    pub(crate) dtmf_duration_ms: u32,
    pub(crate) carrier_wait_secs: u32,
    pub(crate) mtu: u16,
    pub(crate) v42_enabled: bool,
    pub(crate) v42bis_enabled: bool,
    pub(crate) sra_enabled: bool,
}

impl Default for LinkOptions {
    fn default() -> Self {
        Self {
            dial_number: DIAL_NUMBER.to_string(),
            dtmf_duration_ms: 68,
            carrier_wait_secs: 15,
            mtu: 576,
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
            let enable_mon = !self.config.headless || self.config.monitor_enabled;
            let (vw, eps) =
                start_virtual_wire(self.config.duplex, self.audio_params.clone(), enable_mon);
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
            mtu: self.config.mtu,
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
    #[allow(dead_code)]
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
