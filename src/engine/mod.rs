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

use crate::at::{AtMode, AtProcessor};
use crate::audio::coreaudio::{list_audio_devices, start_coreaudio, AudioDeviceInventory};
use crate::audio::virtual_wire::start_virtual_wire;
use crate::audio::{ActiveAudioHandle, LiveAudioParams};
use crate::config::{
    AppConfig, DuplexMode, HandshakeStyle, ModemPreset, NodeRole, ValidatedNetworkConfig, Vx1Tier,
    Vx2Profile,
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
    pub auto_virtual_wire_notice: Option<String>,
    session: Option<RunningSession>,
    headless_at: Option<AtProcessor>,
    test_seq: u64,
}

impl ModemEngine {
    pub fn new(mut config: AppConfig) -> Self {
        let (node_a, node_b) = build_initial_node_telemetry(&config);
        let telemetry = SharedTelemetry::new(node_a, node_b);
        telemetry.set_v42_mode(config.v42_enabled, config.v42bis_enabled);
        let audio_params = LiveAudioParams::new(
            config.monitor_enabled,
            config.monitor_volume,
            config.snr_db,
            config.pstn_filter,
        );
        audio_params.set_rx_gain(config.rx_gain);
        audio_params.set_rx_agc(config.rx_agc);
        audio_params.set_echo_blank_ms(config.echo_blank_ms);
        audio_params.set_room_echo_enabled(config.room_echo_enabled);
        audio_params.set_room_echo_delay_ms(config.room_echo_delay_ms.round().clamp(0.0, 80.0) as u32);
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

        let mut auto_virtual_wire_notice = None;
        if should_auto_enable_virtual_wire(&config, &devices) {
            config.virtual_wire = true;
            let notice = "No virtual audio cable detected (BlackHole / VB-Cable / null-sink); using built-in Virtual Wire.".to_string();
            telemetry.push_log(notice.clone());
            auto_virtual_wire_notice = Some(notice);
        }

        Self {
            config,
            telemetry,
            audio_params,
            filter_multicast,
            devices,
            auto_virtual_wire_notice,
            session: None,
            headless_at: None,
            test_seq: 0,
        }
    }

    /// True if any known virtual loopback audio cable is present in the discovered device inventory.
    #[allow(dead_code)]
    pub fn has_virtual_loopback_cable(&self) -> bool {
        devices_have_virtual_loopback(&self.devices)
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

    /// Rebuild telemetry node slots when topology, role, or configured IPs change while disconnected.
    #[allow(dead_code)]
    pub fn apply_topology_change(&mut self) {
        if self.is_running() {
            return;
        }
        let (node_a, node_b) = build_initial_node_telemetry(&self.config);
        self.telemetry.reset_nodes(node_a, node_b);
    }

    /// Toggle V.X2 Dynamic Seamless Rate Adaptation (`AT+SRA=0/1`).
    #[allow(dead_code)]
    pub fn set_sra_enabled(&mut self, enabled: bool) {
        self.config.sra_enabled = enabled;
        self.telemetry.push_log(format!(
            "V.X2 Dynamic SRA: {} (active on connect)",
            if enabled { "ON (+SRA=1)" } else { "OFF (+SRA=0)" }
        ));
    }

    /// Reset configured TUN IPv4 addresses to defaults for the active topology/role and refresh telemetry.
    #[allow(dead_code)]
    pub fn reset_default_ips(&mut self) {
        if self.config.is_loopback || self.config.node_role == NodeRole::Caller {
            self.config.local_ip = "10.66.0.1".to_string();
            self.config.peer_ip = "10.66.0.2".to_string();
        } else {
            self.config.local_ip = "10.66.0.2".to_string();
            self.config.peer_ip = "10.66.0.1".to_string();
        }
        self.config.node_b_local_ip = "10.66.1.1".to_string();
        self.config.node_b_peer_ip = "10.66.1.2".to_string();
        self.apply_topology_change();
    }

    /// Execute one Hayes/V.250 AT command line and return the formatted response text (for headless CLI).
    #[allow(dead_code)]
    pub fn execute_at_command(&mut self, cmd: &str) -> String {
        let mut at = self.headless_at.take().unwrap_or_else(|| {
            let mut p = AtProcessor::new(
                &self.config.dial_number,
                self.config.monitor_enabled,
                self.config.monitor_volume,
            );
            p.echo = false;
            p
        });
        at.s_regs.s11_dtmf_ms = self.config.dtmf_duration_ms.clamp(40, 200) as u8;
        at.s_regs.s7_carrier_wait_secs = self.config.carrier_wait_secs.clamp(3, 90) as u8;
        if !self.config.dial_number.is_empty() {
            at.last_dialed = self.config.dial_number.clone();
        }
        if at.mode == AtMode::OnlineData {
            at.mode = AtMode::OnlineCommand;
        }
        at.clear();
        at.execute_line(cmd, self);
        let out = at
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if at.mode == AtMode::OnlineData {
            at.mode = AtMode::OnlineCommand;
        }
        self.headless_at = Some(at);
        out
    }

    /// Dial, open audio & virtual TUN interfaces, run the live two-way acoustic handshake, and bring link online.
    pub fn connect(&mut self) -> Result<(), String> {
        let net = if self.config.no_tun {
            self.config.validate_network().unwrap_or(ValidatedNetworkConfig {
                a_local: Ipv4Addr::new(10, 66, 0, 1),
                a_peer: Ipv4Addr::new(10, 66, 0, 2),
                b_local: Ipv4Addr::new(10, 66, 1, 1),
                b_peer: Ipv4Addr::new(10, 66, 1, 2),
                mtu: self.config.mtu.clamp(256, 1500),
            })
        } else {
            self.config.validate_network()?
        };

        self.hang_up();

        // Normalize mono duplex mode per standard:
        // - FDD-capable standards (Bell 103 / V.21 / V.22 / V.22bis) always use full-duplex FDD Mono.
        // - Single-band standards (Bell 202 / V.29 / V.32 / V.X1 / V.X2) use Half-Duplex or AEC Mono.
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
            match (
                UtunDevice::open(net.a_local, net.a_peer, net.mtu),
                UtunDevice::open(net.b_local, net.b_peer, net.mtu),
            ) {
                (Ok(ua), Ok(ub)) => {
                    node_a_tel.interface_name = ua.name().to_string();
                    if let Some(ref mut nb) = node_b_tel {
                        nb.interface_name = ub.name().to_string();
                    }
                    self.telemetry.push_log(format!(
                        "Opened {} ({} -> {}) and {} ({} -> {}) MTU {}",
                        ua.name(),
                        net.a_local,
                        net.a_peer,
                        ub.name(),
                        net.b_local,
                        net.b_peer,
                        net.mtu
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
            match UtunDevice::open(net.a_local, net.a_peer, net.mtu) {
                Ok(ua) => {
                    node_a_tel.interface_name = ua.name().to_string();
                    self.telemetry.push_log(format!(
                        "Opened {} ({} -> {}) MTU {}",
                        ua.name(),
                        net.a_local,
                        net.a_peer,
                        net.mtu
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
            mtu: net.mtu,
            v42_enabled: self.config.v42_enabled,
            v42bis_enabled: self.config.v42bis_enabled,
            sra_enabled: self.config.sra_enabled,
        };

        // 3. Spawn per-node lifecycle workers (Handshake -> Online TX/RX).
        if self.config.is_loopback {
            let ready_count = Arc::new(AtomicUsize::new(0));
            let failed_flag = Arc::new(AtomicBool::new(false));
            let (nat_a_rx, nat_b_rx) =
                LoopbackNatRule::pair(net.a_local, net.a_peer, net.b_local, net.b_peer);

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
                Some(nat_a_rx),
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
                Some(nat_b_rx),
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

    /// Convenience alias sending a single test frame from Node A (used by headless CLI).
    #[allow(dead_code)]
    pub fn send_test_packet(&mut self) {
        self.send_test_frame(false);
    }

    /// Send `count` alternating test frames across the link (used by GUI burst & headless CLI).
    #[allow(dead_code)]
    pub fn send_test_burst(&mut self, count: usize) {
        let is_loopback = self.config.is_loopback;
        for i in 0..count {
            self.send_test_frame(is_loopback && i % 2 == 1);
        }
    }

    /// Send a burst of test frames in both directions (great for filling the constellation diagram).
    pub fn send_constellation_burst(&mut self) {
        self.send_test_burst(4);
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

fn is_known_virtual_loopback_device(name: &str) -> bool {
    let lc = name.to_ascii_lowercase();
    const NEEDLES: &[&str] = &[
        "blackhole",
        "vb-audio",
        "vb-cable",
        "cable input",
        "cable output",
        "modem_cable",
        "soundflower",
        "loopback",
        "virtual cable",
        "monitor of",
        "null-sink",
        "null sink",
        "virtual_sink",
    ];
    NEEDLES.iter().any(|needle| lc.contains(needle))
}

fn devices_have_virtual_loopback(devices: &AudioDeviceInventory) -> bool {
    devices
        .duplex_devices
        .iter()
        .chain(devices.output_devices.iter())
        .chain(devices.input_devices.iter())
        .any(|name| is_known_virtual_loopback_device(name))
}

fn should_auto_enable_virtual_wire(config: &AppConfig, devices: &AudioDeviceInventory) -> bool {
    !config.virtual_wire
        && !config.explicit_audio_selection
        && config.is_loopback
        && !devices_have_virtual_loopback(devices)
}

fn build_initial_node_telemetry(config: &AppConfig) -> (NodeTelemetry, Option<NodeTelemetry>) {
    if config.is_loopback {
        (
            NodeTelemetry::new(
                "Node A (Caller)",
                config.local_ip.clone(),
                config.peer_ip.clone(),
            ),
            Some(NodeTelemetry::new(
                "Node B (Answerer)",
                config.node_b_local_ip.clone(),
                config.node_b_peer_ip.clone(),
            )),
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

#[cfg(test)]
mod engine_unit_tests {
    use super::*;
    use crate::config::CliArgs;
    use clap::Parser;

    #[test]
    fn virtual_loopback_cable_detection_matches_only_known_cables() {
        let positives = [
            "BlackHole 2ch",
            "CABLE Input (VB-Audio Virtual Cable)",
            "CABLE Output (VB-Audio Virtual Cable)",
            "VB-Cable Virtual Audio",
            "modem_cable",
            "Soundflower (2ch)",
            "Loopback Audio",
            "Monitor of modem_cable",
            "PipeWire null-sink",
            "PulseAudio Null Sink",
            "virtual_sink_stereo",
        ];
        for name in positives {
            let inv = AudioDeviceInventory {
                output_devices: vec![name.to_string()],
                input_devices: vec![],
                duplex_devices: vec![],
            };
            assert!(
                devices_have_virtual_loopback(&inv),
                "expected '{}' to be detected as virtual loopback cable",
                name
            );
        }

        let negatives = [
            "MacBook Pro Speakers",
            "MacBook Pro Microphone",
            "Realtek(R) Audio",
            "pipewire",
            "default",
            "pulse",
            "null",
            "USB Audio CODEC",
        ];
        let neg_inv = AudioDeviceInventory {
            output_devices: negatives.iter().map(|s| s.to_string()).collect(),
            input_devices: negatives.iter().map(|s| s.to_string()).collect(),
            duplex_devices: vec!["pipewire".to_string(), "default".to_string()],
        };
        assert!(!devices_have_virtual_loopback(&neg_inv));

        // Zero-flag Loopback with no virtual cable auto-enables Virtual Wire.
        let zero_flag = AppConfig::from_cli(CliArgs::parse_from(["modem-tun"]));
        assert!(should_auto_enable_virtual_wire(&zero_flag, &neg_inv));

        // Explicit --device or Node mode or installed BlackHole must NOT auto-enable Virtual Wire.
        let with_dev = AppConfig::from_cli(CliArgs::parse_from(["modem-tun", "--device", "Speakers"]));
        assert!(!should_auto_enable_virtual_wire(&with_dev, &neg_inv));

        let node_mode = AppConfig::from_cli(CliArgs::parse_from(["modem-tun", "node"]));
        assert!(!should_auto_enable_virtual_wire(&node_mode, &neg_inv));

        let with_bh = AudioDeviceInventory {
            output_devices: vec!["BlackHole 2ch".to_string()],
            input_devices: vec!["BlackHole 2ch".to_string()],
            duplex_devices: vec!["BlackHole 2ch".to_string()],
        };
        assert!(!should_auto_enable_virtual_wire(&zero_flag, &with_bh));
    }

    #[test]
    fn engine_initializes_room_echo_and_topology_helpers() {
        let cli = CliArgs::parse_from([
            "modem-tun",
            "--virtual-wire",
            "--no-tun",
            "--room-echo",
            "--room-echo-delay-ms",
            "24.6",
            "loopback",
            "--local-ip",
            "10.77.0.1",
            "--peer-ip",
            "10.77.0.2",
            "--node-b-local-ip",
            "10.77.1.1",
            "--node-b-peer-ip",
            "10.77.1.2",
        ]);
        let mut engine = ModemEngine::new(AppConfig::from_cli(cli));
        assert!(engine.auto_virtual_wire_notice.is_none());
        assert!(engine.audio_params.get_room_echo_enabled());
        assert_eq!(engine.audio_params.get_room_echo_delay_ms(), 25);

        let snap = engine.telemetry.snapshot();
        assert_eq!(snap.node_a.local_ip, "10.77.0.1");
        assert_eq!(snap.node_a.peer_ip, "10.77.0.2");
        let nb = snap.node_b.expect("node_b present in loopback");
        assert_eq!(nb.local_ip, "10.77.1.1");
        assert_eq!(nb.peer_ip, "10.77.1.2");

        // Switch topology to Node (Answerer) and reset default IPs.
        engine.config.is_loopback = false;
        engine.config.node_role = NodeRole::Answerer;
        engine.reset_default_ips();
        let snap2 = engine.telemetry.snapshot();
        assert!(snap2.node_b.is_none());
        assert_eq!(snap2.node_a.name, "Local (Answerer)");
        assert_eq!(snap2.node_a.local_ip, "10.66.0.2");
        assert_eq!(snap2.node_a.peer_ip, "10.66.0.1");

        // SRA toggle & headless AT command execution.
        engine.set_sra_enabled(false);
        assert!(!engine.config.sra_enabled);
        let resp = engine.execute_at_command("AT+SRA?");
        assert!(resp.contains("+SRA: 0"), "unexpected AT+SRA? resp: {}", resp);
        assert!(resp.contains("OK"));
    }
}
