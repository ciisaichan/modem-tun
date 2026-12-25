//! Thread-safe telemetry state shared between DSP/audio workers and the Dear ImGui dashboard.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::{Vx1Tier, Vx2Profile};
use crate::dsp::spectrum::{SpectrumAnalyzer, FFT_BINS};

pub const WAVEFORM_CAPACITY: usize = 2048;
pub const CONSTELLATION_CAPACITY: usize = 1024;
pub const PACKET_HISTORY_CAPACITY: usize = 200;
pub const LOG_HISTORY_CAPACITY: usize = 300;

/// Current connection lifecycle state of the modem engine.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum LinkState {
    Idle,
    WaitingForCall,
    Handshaking,
    Online,
    NoCarrier,
}

impl LinkState {
    pub fn label(self) -> &'static str {
        match self {
            LinkState::Idle => "IDLE",
            LinkState::WaitingForCall => "WAITING",
            LinkState::Handshaking => "DIALING",
            LinkState::Online => "ONLINE",
            LinkState::NoCarrier => "NO CARRIER",
        }
    }
}

/// One demodulated symbol projected onto the normalized 2D constellation plane `[-1, 1]^2`.
#[derive(Copy, Clone, Debug)]
pub struct ConstellationPoint {
    pub x: f32,
    pub y: f32,
    /// Hard-decision symbol index (`0..1` for BFSK, `0..3` for 4-FSK).
    pub symbol: u8,
    /// Normalized Error Vector Magnitude relative to ideal target (`0.0` = ideal).
    pub evm: f32,
}

/// Summary record displayed in the live Packet Inspector table.
#[derive(Clone, Debug)]
pub struct PacketRecord {
    pub timestamp_sec: f64,
    pub direction: String,
    pub protocol: String,
    pub summary: String,
    pub size_bytes: usize,
    pub airtime_ms: f32,
    pub crc_ok: bool,
}

/// Per-endpoint counters, LED state, and demodulator constellation points.
#[derive(Clone, Debug)]
pub struct NodeTelemetry {
    pub name: String,
    pub interface_name: String,
    pub local_ip: String,
    pub peer_ip: String,
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub crc_errors: u64,
    pub header_errors: u64,
    pub tx_drops: u64,
    pub sync_locks: u64,
    pub tx_queue_depth: usize,
    pub tx_bps: f32,
    pub rx_bps: f32,
    pub carrier_detect: bool,
    pub tx_led_until: Option<Instant>,
    pub rx_led_until: Option<Instant>,
    pub err_led_until: Option<Instant>,
    /// Pulses hot when V.42 LAPM ARQ rescues a frame via retransmission.
    pub ec_flash_until: Option<Instant>,
    /// Pulses bright when V.42bis compression compresses/decompresses a frame.
    pub dc_led_until: Option<Instant>,
    pub v42_retransmits: u64,
    pub v42_acks: u64,
    pub v42_raw_bytes: u64,
    pub v42_wire_bytes: u64,
    /// Number of dynamic V.X2 SRA rate adaptations performed on this node's TX/RX.
    pub sra_switches: u64,
    /// Active V.X2 profile currently received from peer (for asymmetric SRA telemetry).
    pub rx_vx2_profile: Option<Vx2Profile>,
    /// Active V.X2 profile currently transmitted by this node (for asymmetric SRA telemetry).
    pub tx_vx2_profile: Option<Vx2Profile>,
    /// Live smoothed per-subband SNR (dB) across `SB0..SB7`.
    pub subband_snr_db: [f32; 8],
    /// Live smoothed per-subband attenuation (dB) across `SB0..SB7`.
    pub subband_atten_db: [f32; 8],
    /// Live 228-bin (`0.38..21.66 kHz`) subcarrier SNR curve (dB) for Channel Diagnostics UI.
    pub bin_snr_db: Vec<f32>,
    /// Live Acoustic Echo Canceller ERLE (dB) when AEC 2-wire full-duplex is active.
    pub aec_erle_db: f32,
    /// Estimated bulk echo delay in milliseconds.
    pub aec_delay_ms: f32,
    /// Downsampled magnitude envelope (`0..1`) of the active AEC foreground echo impulse response (`0..53 ms`).
    pub aec_ir_preview: Vec<f32>,
    pub evm_rms_percent: f32,
    /// Real acoustic line SNR (dB) measured during V.34 / V.X1 comb probing (when available).
    pub measured_snr_db: Option<f32>,
    /// Usable upper cutoff frequency (Hz) measured by the `V.X1-HS` wideband probe.
    pub measured_fmax_hz: Option<f32>,
    pub constellation: VecDeque<ConstellationPoint>,
    // Internal sliding-window bitrate estimator fields.
    last_rate_tick: Instant,
    bytes_tx_window: u64,
    bytes_rx_window: u64,
}

impl NodeTelemetry {
    pub fn new(name: impl Into<String>, local_ip: impl Into<String>, peer_ip: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            interface_name: "dry-run".to_string(),
            local_ip: local_ip.into(),
            peer_ip: peer_ip.into(),
            tx_packets: 0,
            rx_packets: 0,
            tx_bytes: 0,
            rx_bytes: 0,
            crc_errors: 0,
            header_errors: 0,
            tx_drops: 0,
            sync_locks: 0,
            tx_queue_depth: 0,
            tx_bps: 0.0,
            rx_bps: 0.0,
            carrier_detect: false,
            tx_led_until: None,
            rx_led_until: None,
            err_led_until: None,
            ec_flash_until: None,
            dc_led_until: None,
            v42_retransmits: 0,
            v42_acks: 0,
            v42_raw_bytes: 0,
            v42_wire_bytes: 0,
            sra_switches: 0,
            rx_vx2_profile: None,
            tx_vx2_profile: None,
            subband_snr_db: [0.0; 8],
            subband_atten_db: [0.0; 8],
            bin_snr_db: Vec::new(),
            aec_erle_db: 0.0,
            aec_delay_ms: 0.0,
            aec_ir_preview: Vec::new(),
            evm_rms_percent: 0.0,
            measured_snr_db: None,
            measured_fmax_hz: None,
            constellation: VecDeque::with_capacity(CONSTELLATION_CAPACITY),
            last_rate_tick: Instant::now(),
            bytes_tx_window: 0,
            bytes_rx_window: 0,
        }
    }

    pub fn is_tx_lit(&self, now: Instant) -> bool {
        self.tx_led_until.map(|t| now < t).unwrap_or(false)
    }

    pub fn is_rx_lit(&self, now: Instant) -> bool {
        self.rx_led_until.map(|t| now < t).unwrap_or(false)
    }

    pub fn is_err_lit(&self, now: Instant) -> bool {
        self.err_led_until.map(|t| now < t).unwrap_or(false)
    }

    pub fn is_ec_flashing(&self, now: Instant) -> bool {
        self.ec_flash_until.map(|t| now < t).unwrap_or(false)
    }

    pub fn is_dc_lit(&self, now: Instant) -> bool {
        self.dc_led_until.map(|t| now < t).unwrap_or(false)
    }

    pub fn record_v42_retransmit(&mut self) {
        self.v42_retransmits += 1;
        let until = Instant::now() + Duration::from_millis(550);
        self.ec_flash_until = Some(until);
        self.tx_led_until = Some(Instant::now() + Duration::from_millis(220));
    }

    pub fn record_v42_ack(&mut self, count: u64) {
        self.v42_acks += count;
    }

    pub fn record_v42_comp_stats(&mut self, raw_bytes: usize, wire_bytes: usize, compressed: bool) {
        self.v42_raw_bytes += raw_bytes as u64;
        self.v42_wire_bytes += wire_bytes as u64;
        if compressed {
            self.dc_led_until = Some(Instant::now() + Duration::from_millis(450));
        }
    }

    pub fn compression_ratio(&self) -> f32 {
        if self.v42_raw_bytes == 0 || self.v42_wire_bytes == 0 {
            1.0
        } else {
            (self.v42_raw_bytes as f32 / self.v42_wire_bytes as f32).clamp(1.0, 9.9)
        }
    }

    pub fn record_tx(&mut self, bytes: usize) {
        self.tx_packets += 1;
        self.tx_bytes += bytes as u64;
        self.bytes_tx_window += bytes as u64;
        self.tx_led_until = Some(Instant::now() + Duration::from_millis(220));
    }

    pub fn record_rx_ok(&mut self, bytes: usize) {
        self.rx_packets += 1;
        self.rx_bytes += bytes as u64;
        self.bytes_rx_window += bytes as u64;
        self.rx_led_until = Some(Instant::now() + Duration::from_millis(220));
    }

    pub fn record_crc_error(&mut self) {
        self.crc_errors += 1;
        self.err_led_until = Some(Instant::now() + Duration::from_millis(650));
    }

    pub fn record_header_error(&mut self) {
        self.header_errors += 1;
        self.err_led_until = Some(Instant::now() + Duration::from_millis(450));
    }

    pub fn push_constellation(&mut self, points: &[ConstellationPoint]) {
        if points.is_empty() {
            return;
        }
        for &pt in points {
            if self.constellation.len() >= CONSTELLATION_CAPACITY {
                self.constellation.pop_front();
            }
            self.constellation.push_back(pt);
        }
        // Compute rolling RMS EVM across the retained constellation buffer.
        let sum_sq: f32 = self.constellation.iter().map(|p| p.evm * p.evm).sum();
        let rms = (sum_sq / self.constellation.len() as f32).sqrt();
        self.evm_rms_percent = (rms * 100.0).min(200.0);
    }

    pub fn tick_rates(&mut self, now: Instant) {
        let elapsed = now.duration_since(self.last_rate_tick).as_secs_f32();
        if elapsed >= 0.5 {
            let inst_tx = (self.bytes_tx_window as f32 * 8.0) / elapsed;
            let inst_rx = (self.bytes_rx_window as f32 * 8.0) / elapsed;
            self.tx_bps = self.tx_bps * 0.4 + inst_tx * 0.6;
            self.rx_bps = self.rx_bps * 0.4 + inst_rx * 0.6;
            if self.tx_bps < 1.0 {
                self.tx_bps = 0.0;
            }
            if self.rx_bps < 1.0 {
                self.rx_bps = 0.0;
            }
            self.bytes_tx_window = 0;
            self.bytes_rx_window = 0;
            self.last_rate_tick = now;
        }
    }

    pub fn clear_constellation(&mut self) {
        self.constellation.clear();
        self.evm_rms_percent = 0.0;
    }
}

/// Complete telemetry snapshot used by the Dear ImGui frontend to render one frame.
#[derive(Clone, Debug)]
pub struct TelemetrySnapshot {
    pub link_state: LinkState,
    pub handshake_stage: String,
    pub active_backend: String,
    pub negotiated_vx1_tier: Option<Vx1Tier>,
    pub negotiated_vx2_profile: Option<Vx2Profile>,
    pub v42_active: bool,
    pub v42bis_active: bool,
    pub node_a: NodeTelemetry,
    pub node_b: Option<NodeTelemetry>,
    pub wave_ch0: Vec<f32>,
    pub wave_ch1: Vec<f32>,
    pub fft_ch0: Vec<f32>,
    pub fft_ch1: Vec<f32>,
    pub packets: Vec<PacketRecord>,
    pub logs: Vec<String>,
}

struct TelemetryInner {
    start_time: Instant,
    link_state: LinkState,
    handshake_stage: String,
    active_backend: String,
    negotiated_vx1_tier: Option<Vx1Tier>,
    negotiated_vx2_profile: Option<Vx2Profile>,
    v42_active: bool,
    v42bis_active: bool,
    node_a: NodeTelemetry,
    node_b: Option<NodeTelemetry>,
    wave_ch0: VecDeque<f32>,
    wave_ch1: VecDeque<f32>,
    fft_ch0: Vec<f32>,
    fft_ch1: Vec<f32>,
    fft_analyzer: SpectrumAnalyzer,
    samples_since_fft_ch0: usize,
    samples_since_fft_ch1: usize,
    packets: VecDeque<PacketRecord>,
    logs: VecDeque<String>,
}

/// Thread-safe handle to shared modem telemetry.
#[derive(Clone)]
pub struct SharedTelemetry {
    inner: Arc<Mutex<TelemetryInner>>,
}

impl SharedTelemetry {
    pub fn new(node_a: NodeTelemetry, node_b: Option<NodeTelemetry>) -> Self {
        let inner = TelemetryInner {
            start_time: Instant::now(),
            link_state: LinkState::Idle,
            handshake_stage: String::new(),
            active_backend: "Disconnected".to_string(),
            negotiated_vx1_tier: None,
            negotiated_vx2_profile: None,
            v42_active: true,
            v42bis_active: true,
            node_a,
            node_b,
            wave_ch0: VecDeque::from(vec![0.0; WAVEFORM_CAPACITY]),
            wave_ch1: VecDeque::from(vec![0.0; WAVEFORM_CAPACITY]),
            fft_ch0: vec![-90.0; FFT_BINS],
            fft_ch1: vec![-90.0; FFT_BINS],
            fft_analyzer: SpectrumAnalyzer::new(),
            samples_since_fft_ch0: 0,
            samples_since_fft_ch1: 0,
            packets: VecDeque::with_capacity(PACKET_HISTORY_CAPACITY),
            logs: VecDeque::with_capacity(LOG_HISTORY_CAPACITY),
        };
        Self {
            inner: Arc::new(Mutex::new(inner)),
        }
    }

    pub fn set_link_state(&self, state: LinkState) {
        if let Ok(mut g) = self.inner.lock() {
            g.link_state = state;
            if state != LinkState::Handshaking && state != LinkState::WaitingForCall {
                g.handshake_stage.clear();
            }
        }
    }

    pub fn set_handshake_stage(&self, stage: impl Into<String>) {
        if let Ok(mut g) = self.inner.lock() {
            g.handshake_stage = stage.into();
        }
    }

    pub fn set_active_backend(&self, label: impl Into<String>) {
        if let Ok(mut g) = self.inner.lock() {
            g.active_backend = label.into();
        }
    }

    pub fn set_negotiated_vx1_tier(&self, tier: Option<Vx1Tier>) {
        if let Ok(mut g) = self.inner.lock() {
            g.negotiated_vx1_tier = tier;
        }
    }

    pub fn negotiated_vx1_tier(&self) -> Option<Vx1Tier> {
        self.inner.lock().ok().and_then(|g| g.negotiated_vx1_tier)
    }

    pub fn set_negotiated_vx2_profile(&self, profile: Option<Vx2Profile>) {
        if let Ok(mut g) = self.inner.lock() {
            g.negotiated_vx2_profile = profile;
        }
    }

    pub fn negotiated_vx2_profile(&self) -> Option<Vx2Profile> {
        self.inner.lock().ok().and_then(|g| g.negotiated_vx2_profile)
    }

    pub fn set_v42_mode(&self, v42: bool, v42bis: bool) {
        if let Ok(mut g) = self.inner.lock() {
            g.v42_active = v42;
            g.v42bis_active = v42 && v42bis;
        }
    }

    pub fn reset_nodes(&self, node_a: NodeTelemetry, node_b: Option<NodeTelemetry>) {
        if let Ok(mut g) = self.inner.lock() {
            g.node_a = node_a;
            g.node_b = node_b;
        }
    }

    pub fn update_node<F: FnOnce(&mut NodeTelemetry)>(&self, is_node_b: bool, f: F) {
        if let Ok(mut g) = self.inner.lock() {
            if is_node_b {
                if let Some(ref mut nb) = g.node_b {
                    f(nb);
                }
            } else {
                f(&mut g.node_a);
            }
        }
    }

    pub fn push_waveform(&self, channel: usize, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.inner.lock() {
            let g = &mut *guard;
            let (buf, counter) = if channel == 0 {
                (&mut g.wave_ch0, &mut g.samples_since_fft_ch0)
            } else {
                (&mut g.wave_ch1, &mut g.samples_since_fft_ch1)
            };
            for &s in samples {
                if buf.len() >= WAVEFORM_CAPACITY {
                    buf.pop_front();
                }
                buf.push_back(s);
            }
            *counter += samples.len();
            if *counter >= 512 {
                *counter = 0;
                // Extract the latest 2048 samples for high-resolution 23.4 Hz/bin spectrum analysis.
                let tail: Vec<f32> = buf.iter().copied().collect();
                let bins = g.fft_analyzer.compute_db(&tail);
                if channel == 0 {
                    g.fft_ch0 = bins;
                } else {
                    g.fft_ch1 = bins;
                }
            }
        }
    }

    pub fn record_packet(
        &self,
        direction: impl Into<String>,
        protocol: impl Into<String>,
        summary: impl Into<String>,
        size_bytes: usize,
        airtime_ms: f32,
        crc_ok: bool,
    ) {
        if let Ok(mut g) = self.inner.lock() {
            let ts = g.start_time.elapsed().as_secs_f64();
            if g.packets.len() >= PACKET_HISTORY_CAPACITY {
                g.packets.pop_front();
            }
            g.packets.push_back(PacketRecord {
                timestamp_sec: ts,
                direction: direction.into(),
                protocol: protocol.into(),
                summary: summary.into(),
                size_bytes,
                airtime_ms,
                crc_ok,
            });
        }
    }

    pub fn push_log(&self, line: impl Into<String>) {
        let msg = line.into();
        tracing::info!("{}", msg);
        if let Ok(mut g) = self.inner.lock() {
            let ts = g.start_time.elapsed().as_secs_f64();
            if g.logs.len() >= LOG_HISTORY_CAPACITY {
                g.logs.pop_front();
            }
            g.logs.push_back(format!("[{:7.2}s] {}", ts, msg));
        }
    }

    pub fn clear_constellations(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.node_a.clear_constellation();
            if let Some(ref mut nb) = g.node_b {
                nb.clear_constellation();
            }
        }
    }

    pub fn clear_logs(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.logs.clear();
        }
    }

    pub fn clear_packets(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.packets.clear();
        }
    }

    pub fn snapshot(&self) -> TelemetrySnapshot {
        let mut g = self.inner.lock().unwrap();
        let now = Instant::now();
        g.node_a.tick_rates(now);
        if let Some(ref mut nb) = g.node_b {
            nb.tick_rates(now);
        }
        TelemetrySnapshot {
            link_state: g.link_state,
            handshake_stage: g.handshake_stage.clone(),
            active_backend: g.active_backend.clone(),
            negotiated_vx1_tier: g.negotiated_vx1_tier,
            negotiated_vx2_profile: g.negotiated_vx2_profile,
            v42_active: g.v42_active,
            v42bis_active: g.v42bis_active,
            node_a: g.node_a.clone(),
            node_b: g.node_b.clone(),
            wave_ch0: g.wave_ch0.iter().copied().collect(),
            wave_ch1: g.wave_ch1.iter().copied().collect(),
            fft_ch0: g.fft_ch0.clone(),
            fft_ch1: g.fft_ch1.clone(),
            packets: g.packets.iter().cloned().collect(),
            logs: g.logs.iter().cloned().collect(),
        }
    }
}
