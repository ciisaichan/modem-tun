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

    /// Copy all fields from `src` into `self` while reusing existing heap allocations (`Vec` / `VecDeque` / `String`).
    pub fn copy_from_reusing(&mut self, src: &NodeTelemetry) {
        if self.name != src.name {
            self.name.clone_from(&src.name);
        }
        if self.interface_name != src.interface_name {
            self.interface_name.clone_from(&src.interface_name);
        }
        if self.local_ip != src.local_ip {
            self.local_ip.clone_from(&src.local_ip);
        }
        if self.peer_ip != src.peer_ip {
            self.peer_ip.clone_from(&src.peer_ip);
        }
        self.tx_packets = src.tx_packets;
        self.rx_packets = src.rx_packets;
        self.tx_bytes = src.tx_bytes;
        self.rx_bytes = src.rx_bytes;
        self.crc_errors = src.crc_errors;
        self.header_errors = src.header_errors;
        self.tx_drops = src.tx_drops;
        self.sync_locks = src.sync_locks;
        self.tx_queue_depth = src.tx_queue_depth;
        self.tx_bps = src.tx_bps;
        self.rx_bps = src.rx_bps;
        self.carrier_detect = src.carrier_detect;
        self.tx_led_until = src.tx_led_until;
        self.rx_led_until = src.rx_led_until;
        self.err_led_until = src.err_led_until;
        self.ec_flash_until = src.ec_flash_until;
        self.dc_led_until = src.dc_led_until;
        self.v42_retransmits = src.v42_retransmits;
        self.v42_acks = src.v42_acks;
        self.v42_raw_bytes = src.v42_raw_bytes;
        self.v42_wire_bytes = src.v42_wire_bytes;
        self.sra_switches = src.sra_switches;
        self.rx_vx2_profile = src.rx_vx2_profile;
        self.tx_vx2_profile = src.tx_vx2_profile;
        self.subband_snr_db = src.subband_snr_db;
        self.subband_atten_db = src.subband_atten_db;
        self.bin_snr_db.clear();
        self.bin_snr_db.extend_from_slice(&src.bin_snr_db);
        self.aec_erle_db = src.aec_erle_db;
        self.aec_delay_ms = src.aec_delay_ms;
        self.aec_ir_preview.clear();
        self.aec_ir_preview.extend_from_slice(&src.aec_ir_preview);
        self.evm_rms_percent = src.evm_rms_percent;
        self.measured_snr_db = src.measured_snr_db;
        self.measured_fmax_hz = src.measured_fmax_hz;
        self.constellation.clear();
        let (s1, s2) = src.constellation.as_slices();
        self.constellation.extend(s1.iter().copied());
        self.constellation.extend(s2.iter().copied());
        self.last_rate_tick = src.last_rate_tick;
        self.bytes_tx_window = src.bytes_tx_window;
        self.bytes_rx_window = src.bytes_rx_window;
    }
}

/// Fixed-capacity circular waveform ring storing the most recent `WAVEFORM_CAPACITY` samples
/// with bulk slice writes (zero per-sample deque overhead).
struct WaveRing {
    buf: [f32; WAVEFORM_CAPACITY],
    write_pos: usize,
    version: u64,
}

impl WaveRing {
    fn new() -> Self {
        Self {
            buf: [0.0; WAVEFORM_CAPACITY],
            write_pos: 0,
            version: 0,
        }
    }

    fn push_slice(&mut self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let n = samples.len();
        if n >= WAVEFORM_CAPACITY {
            self.buf
                .copy_from_slice(&samples[n - WAVEFORM_CAPACITY..n]);
            self.write_pos = 0;
        } else {
            let first = (WAVEFORM_CAPACITY - self.write_pos).min(n);
            self.buf[self.write_pos..self.write_pos + first].copy_from_slice(&samples[..first]);
            let rem = n - first;
            if rem > 0 {
                self.buf[..rem].copy_from_slice(&samples[first..]);
            }
            self.write_pos = (self.write_pos + n) % WAVEFORM_CAPACITY;
        }
        self.version = self.version.wrapping_add(1);
    }

    fn copy_chronological_into(&self, dst: &mut Vec<f32>) {
        dst.clear();
        dst.reserve(WAVEFORM_CAPACITY);
        dst.extend_from_slice(&self.buf[self.write_pos..]);
        dst.extend_from_slice(&self.buf[..self.write_pos]);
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
    pub tx_underruns: u64,
    pub rx_overruns: u64,
    pub node_a: NodeTelemetry,
    pub node_b: Option<NodeTelemetry>,
    pub wave_ch0: Vec<f32>,
    pub wave_ch1: Vec<f32>,
    pub fft_ch0: Vec<f32>,
    pub fft_ch1: Vec<f32>,
    pub packets: Arc<Vec<Arc<PacketRecord>>>,
    pub logs: Arc<Vec<Arc<str>>>,
}

impl TelemetrySnapshot {
    /// Pre-allocate an empty reusable snapshot buffer for zero-allocation per-frame GUI updates.
    pub fn empty() -> Self {
        Self {
            link_state: LinkState::Idle,
            handshake_stage: String::new(),
            active_backend: String::new(),
            negotiated_vx1_tier: None,
            negotiated_vx2_profile: None,
            v42_active: true,
            v42bis_active: true,
            tx_underruns: 0,
            rx_overruns: 0,
            node_a: NodeTelemetry::new("", "", ""),
            node_b: None,
            wave_ch0: vec![0.0; WAVEFORM_CAPACITY],
            wave_ch1: vec![0.0; WAVEFORM_CAPACITY],
            fft_ch0: vec![-90.0; FFT_BINS],
            fft_ch1: vec![-90.0; FFT_BINS],
            packets: Arc::new(Vec::new()),
            logs: Arc::new(Vec::new()),
        }
    }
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
    tx_underruns: u64,
    rx_overruns: u64,
    node_a: NodeTelemetry,
    node_b: Option<NodeTelemetry>,
    wave_ch0: WaveRing,
    wave_ch1: WaveRing,
    packets: VecDeque<Arc<PacketRecord>>,
    packets_cache: Arc<Vec<Arc<PacketRecord>>>,
    packets_dirty: bool,
    logs: VecDeque<Arc<str>>,
    logs_cache: Arc<Vec<Arc<str>>>,
    logs_dirty: bool,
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
            tx_underruns: 0,
            rx_overruns: 0,
            node_a,
            node_b,
            wave_ch0: WaveRing::new(),
            wave_ch1: WaveRing::new(),
            packets: VecDeque::with_capacity(PACKET_HISTORY_CAPACITY),
            packets_cache: Arc::new(Vec::new()),
            packets_dirty: false,
            logs: VecDeque::with_capacity(LOG_HISTORY_CAPACITY),
            logs_cache: Arc::new(Vec::new()),
            logs_dirty: false,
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

    pub fn set_audio_xruns(&self, tx_underruns: u64, rx_overruns: u64) {
        if let Ok(mut g) = self.inner.lock() {
            g.tx_underruns = tx_underruns;
            g.rx_overruns = rx_overruns;
        }
    }

    pub fn reset_nodes(&self, node_a: NodeTelemetry, node_b: Option<NodeTelemetry>) {
        if let Ok(mut g) = self.inner.lock() {
            g.node_a = node_a;
            g.node_b = node_b;
            g.tx_underruns = 0;
            g.rx_overruns = 0;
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

    /// Append incoming audio samples to the per-channel waveform ring (O(N) memcpy, zero FFT work
    /// on DSP worker threads — FFTs are computed lazily on the GUI thread only when visible).
    pub fn push_waveform(&self, channel: usize, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.inner.lock() {
            if channel == 0 {
                guard.wave_ch0.push_slice(samples);
            } else {
                guard.wave_ch1.push_slice(samples);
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
            g.packets.push_back(Arc::new(PacketRecord {
                timestamp_sec: ts,
                direction: direction.into(),
                protocol: protocol.into(),
                summary: summary.into(),
                size_bytes,
                airtime_ms,
                crc_ok,
            }));
            g.packets_dirty = true;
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
            let formatted: Arc<str> = Arc::from(format!("[{:7.2}s] {}", ts, msg));
            g.logs.push_back(formatted);
            g.logs_dirty = true;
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
            g.logs_dirty = true;
        }
    }

    pub fn clear_packets(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.packets.clear();
            g.packets_dirty = true;
        }
    }

    /// Populate reusable `dst` in place (zero per-frame heap allocations for waveforms/nodes/packets/logs),
    /// then compute 2048-point FFTs **outside** the mutex ONLY when `fft_analyzer` is provided and new
    /// audio samples have arrived since `last_wave_ver`.
    pub fn snapshot_into(
        &self,
        dst: &mut TelemetrySnapshot,
        fft_analyzer: Option<&mut SpectrumAnalyzer>,
        last_wave_ver: &mut [u64; 2],
    ) {
        let (ver0, ver1) = {
            let mut g = self.inner.lock().unwrap();
            let now = Instant::now();
            g.node_a.tick_rates(now);
            if let Some(ref mut nb) = g.node_b {
                nb.tick_rates(now);
            }

            if g.packets_dirty {
                g.packets_cache = Arc::new(g.packets.iter().cloned().collect());
                g.packets_dirty = false;
            }
            if g.logs_dirty {
                g.logs_cache = Arc::new(g.logs.iter().cloned().collect());
                g.logs_dirty = false;
            }

            dst.link_state = g.link_state;
            if dst.handshake_stage != g.handshake_stage {
                dst.handshake_stage.clone_from(&g.handshake_stage);
            }
            if dst.active_backend != g.active_backend {
                dst.active_backend.clone_from(&g.active_backend);
            }
            dst.negotiated_vx1_tier = g.negotiated_vx1_tier;
            dst.negotiated_vx2_profile = g.negotiated_vx2_profile;
            dst.v42_active = g.v42_active;
            dst.v42bis_active = g.v42bis_active;
            dst.tx_underruns = g.tx_underruns;
            dst.rx_overruns = g.rx_overruns;
            dst.node_a.copy_from_reusing(&g.node_a);
            match (&mut dst.node_b, &g.node_b) {
                (Some(db), Some(sb)) => db.copy_from_reusing(sb),
                (None, Some(sb)) => dst.node_b = Some(sb.clone()),
                (Some(_), None) => dst.node_b = None,
                (None, None) => {}
            }
            g.wave_ch0.copy_chronological_into(&mut dst.wave_ch0);
            g.wave_ch1.copy_chronological_into(&mut dst.wave_ch1);
            dst.packets = Arc::clone(&g.packets_cache);
            dst.logs = Arc::clone(&g.logs_cache);

            (g.wave_ch0.version, g.wave_ch1.version)
        };

        if let Some(analyzer) = fft_analyzer {
            if ver0 != last_wave_ver[0] || dst.fft_ch0.len() != FFT_BINS {
                analyzer.compute_db_into(&dst.wave_ch0, &mut dst.fft_ch0);
                last_wave_ver[0] = ver0;
            }
            if ver1 != last_wave_ver[1] || dst.fft_ch1.len() != FFT_BINS {
                analyzer.compute_db_into(&dst.wave_ch1, &mut dst.fft_ch1);
                last_wave_ver[1] = ver1;
            }
        }
    }

    pub fn snapshot(&self) -> TelemetrySnapshot {
        let mut snap = TelemetrySnapshot::empty();
        let mut ver = [u64::MAX; 2];
        self.snapshot_into(&mut snap, None, &mut ver);
        snap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_tracks_audio_xrun_counters() {
        let empty = TelemetrySnapshot::empty();
        assert_eq!(empty.tx_underruns, 0);
        assert_eq!(empty.rx_overruns, 0);

        let tel = SharedTelemetry::new(NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"), None);
        tel.set_audio_xruns(3, 7);
        let snap = tel.snapshot();
        assert_eq!(snap.tx_underruns, 3);
        assert_eq!(snap.rx_overruns, 7);

        tel.reset_nodes(NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"), None);
        let reset_snap = tel.snapshot();
        assert_eq!(reset_snap.tx_underruns, 0);
        assert_eq!(reset_snap.rx_overruns, 0);
    }
}
