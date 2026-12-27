//! CLI arguments and runtime configuration types for `modem-tun`.

mod preset;
pub mod profile_store;
mod profiles;

pub use self::preset::ModemPreset;
pub use self::profiles::{LdpcRate, Vx1Tier, Vx2Profile, VX2_PILOT_BINS, VX2_SUBBANDS};

use clap::{Parser, Subcommand, ValueEnum};
use std::net::Ipv4Addr;
use std::path::PathBuf;

/// Command-line interface for the `modem-tun` cross-platform IP-over-Audio modem.
#[derive(Parser, Debug, Clone)]
#[command(
    name = "modem-tun",
    version,
    about = "Cross-platform IP-over-Audio dial-up & wideband modem (Bell 103..V.32, V.X1 HyperBand, V.X2 HyperOFDM, AEC; GUI default + --headless)"
)]
pub struct CliArgs {
    /// Operating topology (defaults to dual-TUN loopback when omitted).
    #[command(subcommand)]
    pub command: Option<ModeCommand>,

    /// List available audio output, input, and duplex devices and exit.
    #[arg(long, default_value_t = false, global = true)]
    pub list_devices: bool,

    /// Authentic Bell / ITU-T modulation standard preset.
    #[arg(long, value_enum, default_value_t = ModemPreset::V29_9600, global = true)]
    pub preset: ModemPreset,

    /// Full-duplex channel isolation strategy.
    #[arg(long, value_enum, default_value_t = DuplexMode::StereoSplit, global = true)]
    pub duplex: DuplexMode,

    /// Preferred audio device name substring for both TX & RX (shorthand for `--output-device` + `--input-device`).
    #[arg(long, global = true)]
    pub device: Option<String>,

    /// Preferred audio output (speaker / TX) device name substring.
    #[arg(long, global = true)]
    pub output_device: Option<String>,

    /// Preferred audio input (microphone / RX) device name substring.
    #[arg(long, global = true)]
    pub input_device: Option<String>,

    /// Linear RX input gain multiplier (`0.25..=8.0`, useful for quiet microphones).
    #[arg(long, default_value_t = 1.0, global = true)]
    pub rx_gain: f32,

    /// Enable soft RX automatic gain control (recommended for real speaker + microphone links).
    #[arg(long, default_value_t = false, global = true)]
    pub rx_agc: bool,

    /// Disable RX automatic gain control (overrides default-on AGC in Node mode).
    #[arg(long, default_value_t = false, global = true)]
    pub no_rx_agc: bool,

    /// Acoustic echo-blanking tail holdoff in milliseconds for Half-Duplex Mono mode (`50..=600`).
    #[arg(long, default_value_t = 260, global = true)]
    pub echo_blank_ms: u32,

    /// Enable low-volume speaker monitoring so modulated audio is audible live.
    #[arg(long, default_value_t = false, global = true)]
    pub monitor: bool,

    /// Speaker monitor gain in range 0.0..=1.0.
    #[arg(long, default_value_t = 0.18, global = true)]
    pub monitor_volume: f32,

    /// Handshake protocol mode (`auto`, `classic-v8-v34`, or `off`).
    #[arg(long, value_enum, default_value_t = HandshakeStyle::Auto, global = true)]
    pub handshake_style: HandshakeStyle,

    /// Disable the modem handshake and go online immediately (alias for `--handshake-style off`).
    #[arg(long, default_value_t = false, global = true)]
    pub no_handshake: bool,

    /// Use the in-memory 48 kHz Virtual Wire channel simulator instead of host OS audio hardware.
    #[arg(long, default_value_t = false, global = true)]
    pub virtual_wire: bool,

    /// Simulated channel SNR in dB when Virtual Wire mode is active (>50 dB disables noise).
    #[arg(long, default_value_t = 28.0, global = true)]
    pub snr_db: f32,

    /// Apply a simulated 300–3400 Hz PSTN analog telephone voiceband filter in Virtual Wire mode.
    #[arg(long, default_value_t = false, global = true)]
    pub pstn_filter: bool,

    /// Apply simulated 8 kHz ITU-T G.711 mu-law VoIP codec impairment in Virtual Wire mode.
    #[arg(long, default_value_t = false, global = true)]
    pub voip_g711: bool,

    /// Regional PSTN tone homologation preset (`AT+GCI`: usa/B5, china/26, europe/FD, uk/B4, japan/00).
    #[arg(long, value_enum, default_value_t = RegionCode::Usa, global = true)]
    pub region: RegionCode,

    /// Use 10 PPS rotary pulse dialing (`ATDP`) instead of DTMF tone dialing (`ATDT`).
    #[arg(long, default_value_t = false, global = true)]
    pub pulse_dial: bool,

    /// Local UDP socket address to bind for network PCM audio transport (e.g. `127.0.0.1:19401`).
    #[arg(long, global = true)]
    pub audio_udp_bind: Option<String>,

    /// Remote UDP peer socket address for network PCM audio transport (e.g. `127.0.0.1:19402`).
    #[arg(long, global = true)]
    pub audio_udp_peer: Option<String>,

    /// Encode UDP audio transport frames using 8 kHz ITU-T G.711 mu-law instead of 48 kHz s16le PCM.
    #[arg(long, default_value_t = false, global = true)]
    pub udp_g711: bool,

    /// External helper command bridged over raw 48 kHz s16le PCM stdin/stdout pipes.
    #[arg(long, global = true)]
    pub audio_exec: Option<String>,

    /// Record live stereo TX/RX modem audio to a 48 kHz 16-bit WAV file.
    #[arg(long, global = true)]
    pub record_wav: Option<PathBuf>,

    /// Listen address for external TCP Hayes AT command bridge (e.g. `127.0.0.1:2323`).
    #[arg(long, global = true)]
    pub at_tcp: Option<String>,

    /// Expose a Unix virtual serial PTY symlink (e.g. `/tmp/ttyModem0`) for external AT terminals.
    #[arg(long, global = true)]
    pub pty: Option<PathBuf>,

    /// Ignore any saved user profile (`profile.ini`) on startup and use factory/CLI defaults only.
    #[arg(long, default_value_t = false, global = true)]
    pub no_profile: bool,

    /// Enable simulated multi-tap acoustic room echo in Virtual Wire mono mode (for AEC testing).
    #[arg(long, default_value_t = false, global = true)]
    pub room_echo: bool,

    /// Simulated room echo bulk delay in milliseconds (`0.0..=80.0`) when `--room-echo` is enabled.
    #[arg(long, default_value_t = 18.0, global = true)]
    pub room_echo_delay_ms: f32,

    /// Dry-run without creating virtual TUN interfaces (usable without elevated privileges).
    #[arg(long, default_value_t = false, global = true)]
    pub no_tun: bool,

    /// Disable the multicast/non-unicast IPv4 filter on virtual TUN interfaces.
    #[arg(long, default_value_t = false, global = true)]
    pub no_filter: bool,

    /// MTU configured on virtual TUN interfaces (576 recommended for dial-up responsiveness).
    #[arg(long, default_value_t = 576, global = true)]
    pub mtu: u16,

    /// Run without opening the Dear ImGui GUI window (logs telemetry and accepts AT/control commands on stdin).
    #[arg(long, default_value_t = false, global = true)]
    pub headless: bool,

    /// Periodic status log interval in seconds for `--headless` mode (`0` disables periodic status lines).
    #[arg(long, default_value_t = 5, global = true)]
    pub stats_interval: u64,

    /// Automatically redial after `NO CARRIER` in `--headless` mode.
    #[arg(long, default_value_t = false, global = true)]
    pub auto_redial: bool,

    /// Disable interactive stdin AT/control console in `--headless` mode.
    #[arg(long, default_value_t = false, global = true)]
    pub no_stdin: bool,

    /// Optional TrueType/OpenType font file merged as a fallback into ImGui's default font.
    #[arg(long, global = true)]
    pub fallback_font: Option<PathBuf>,

    /// Auto-detect a system CJK/Unicode fallback font (enabled by default; kept for compatibility).
    #[arg(long, default_value_t = false, global = true)]
    pub system_font_fallback: bool,

    /// Disable automatic system CJK/Unicode fallback font loading (use built-in ASCII ProggyClean only).
    #[arg(long, default_value_t = false, global = true)]
    pub no_system_font_fallback: bool,

    /// Automatically dial and connect immediately on startup.
    #[arg(long, default_value_t = false, global = true)]
    pub auto_connect: bool,

    /// Phone number dialed during the DTMF handshake (configurable live via `ATDT <num>`).
    #[arg(long, default_value = "1145141919", global = true)]
    pub dial_number: String,

    /// Hayes S11 register: DTMF dial tone duration in milliseconds (`40..=200`).
    #[arg(long, default_value_t = 68, global = true)]
    pub dtmf_ms: u32,

    /// Hayes S7 register: wait time for carrier after dialing in seconds (`3..=90`).
    #[arg(long, default_value_t = 15, global = true)]
    pub carrier_wait_secs: u32,

    /// Disable ITU-T V.42 LAPM link-layer ARQ error control (equivalent to `AT&Q0`).
    #[arg(long, default_value_t = false, global = true)]
    pub no_v42: bool,

    /// Disable ITU-T V.42bis link-layer LZ77 data compression (equivalent to `AT%C0`).
    #[arg(long, default_value_t = false, global = true)]
    pub no_v42bis: bool,

    /// Disable V.X2 Dynamic Seamless Rate Adaptation (`AT+SRA=0`).
    #[arg(long, default_value_t = false, global = true)]
    pub no_sra: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ModeCommand {
    /// Single-host dual-TUN loopback over a virtual audio cable or Virtual Wire (Node A <-> Node B with Loopback NAT).
    Loopback {
        /// Local IPv4 address assigned to Node A's virtual TUN interface (default `10.66.0.1`).
        #[arg(long)]
        local_ip: Option<String>,

        /// Peer IPv4 address routed through Node A's virtual TUN interface (default `10.66.0.2`).
        #[arg(long)]
        peer_ip: Option<String>,

        /// Local IPv4 address assigned to Node B's virtual TUN interface (default `10.66.1.1`).
        #[arg(long)]
        node_b_local_ip: Option<String>,

        /// Peer IPv4 address routed through Node B's virtual TUN interface (default `10.66.1.2`).
        #[arg(long)]
        node_b_peer_ip: Option<String>,
    },
    /// Independent single-endpoint mode for two-machine or multi-process operation.
    Node {
        /// Endpoint role (determines stereo channel and FDD frequency band).
        #[arg(long, value_enum, default_value_t = NodeRole::Caller)]
        role: NodeRole,

        /// Local IPv4 address assigned to this node's virtual TUN interface.
        #[arg(long)]
        local_ip: Option<String>,

        /// Peer IPv4 address routed through this node's virtual TUN interface.
        #[arg(long)]
        peer_ip: Option<String>,
    },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum NodeRole {
    /// Originate / Caller endpoint (TX on Ch 0 in Stereo Split, low band in FDD).
    Caller,
    /// Answer / Callee endpoint (TX on Ch 1 in Stereo Split, high band in FDD).
    Answerer,
}

impl NodeRole {
    pub fn label(self) -> &'static str {
        match self {
            NodeRole::Caller => "Caller",
            NodeRole::Answerer => "Answerer",
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum DuplexMode {
    /// Stereo channel isolation: Caller TX=Ch0/RX=Ch1, Answerer TX=Ch1/RX=Ch0 (4-wire / BlackHole / VB-Cable).
    StereoSplit,
    /// Frequency-Division Duplex on a single shared mono channel (Bell 103 / V.21 / V.22 / V.22bis).
    FddMono,
    /// Echo-blanked half-duplex on a single shared mono channel (single-band standards: Bell 202 / V.29 / V.32 / V.X1 / V.X2).
    HalfDuplexMono,
    /// [Experimental] True 2-wire simultaneous full-duplex mono using PBFDAF-MDF Adaptive Acoustic Echo Cancellation (V.32 / V.X1 / V.X2).
    AecFullDuplexMono,
}

impl DuplexMode {
    pub const ALL: [DuplexMode; 4] = [
        DuplexMode::StereoSplit,
        DuplexMode::FddMono,
        DuplexMode::HalfDuplexMono,
        DuplexMode::AecFullDuplexMono,
    ];

    pub fn label(self) -> &'static str {
        match self {
            DuplexMode::StereoSplit => "Stereo Split (4-Wire)",
            DuplexMode::FddMono => "FDD Mono (2-Wire)",
            DuplexMode::HalfDuplexMono => "Half-Duplex Mono (Acoustic)",
            DuplexMode::AecFullDuplexMono => "AEC Full-Duplex (Experimental)",
        }
    }

    pub fn is_mono(self) -> bool {
        matches!(
            self,
            DuplexMode::FddMono | DuplexMode::HalfDuplexMono | DuplexMode::AecFullDuplexMono
        )
    }

    /// Normalize duplex mode to the valid option for `preset`:
    /// - `StereoSplit` is supported by every standard.
    /// - FDD-capable standards (`Bell 103`, `V.21`, `V.22`, `V.22bis`) use `FddMono` for mono
    ///   (true simultaneous full-duplex via separated frequency bands; echo cancellation is redundant).
    /// - Single-band standards (`Bell 202`, `V.29`, `V.32`, `V.X1`, `V.X2`) support BOTH
    ///   `HalfDuplexMono` (echo-blanking) and `AecFullDuplexMono` (true simultaneous 2-wire AEC).
    pub fn normalize_for_preset(self, preset: ModemPreset) -> Self {
        match self {
            DuplexMode::StereoSplit => DuplexMode::StereoSplit,
            DuplexMode::FddMono if !preset.supports_fdd_mono() => DuplexMode::HalfDuplexMono,
            DuplexMode::HalfDuplexMono | DuplexMode::AecFullDuplexMono
                if preset.supports_fdd_mono() =>
            {
                DuplexMode::FddMono
            }
            other => other,
        }
    }

    /// True if `self` is an applicable duplex option for `preset`.
    pub fn is_supported_for(self, preset: ModemPreset) -> bool {
        self.normalize_for_preset(preset) == self
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum HandshakeStyle {
    /// Era-authentic handshake matching the selected standard (Bell 103, V.22bis, V.32, or V.8+V.34 for V.29).
    #[value(name = "auto")]
    Auto,
    /// Force the full iconic ITU-T V.8 + V.34 handshake (ANSam, V.21 CM/JM, 21-tone L1/L2 comb, TRN).
    #[value(name = "classic-v8-v34")]
    ClassicV8V34,
    /// Skip handshake and transition directly to ONLINE data mode.
    #[value(name = "off")]
    Off,
}

impl HandshakeStyle {
    pub const ALL: [HandshakeStyle; 3] = [
        HandshakeStyle::Auto,
        HandshakeStyle::ClassicV8V34,
        HandshakeStyle::Off,
    ];

    pub fn label(self) -> &'static str {
        match self {
            HandshakeStyle::Auto => "Auto (By Standard)",
            HandshakeStyle::ClassicV8V34 => "Classic V.8 + V.34",
            HandshakeStyle::Off => "Off (Instant)",
        }
    }
}

/// Regional PSTN tone homologation presets mapped to ITU-T T.35 country codes (`AT+GCI`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum RegionCode {
    /// USA / North America (T.35 `B5`: 350+440 Hz dial tone, 440+480 Hz ringback).
    #[default]
    #[value(name = "usa", alias = "us", alias = "b5")]
    Usa,
    /// China (T.35 `26`: 450 Hz dial tone and ringback).
    #[value(name = "china", alias = "cn", alias = "26")]
    China,
    /// Europe / ETSI (T.35 `FD`: 425 Hz dial tone and ringback).
    #[value(name = "europe", alias = "eu", alias = "fd")]
    Europe,
    /// United Kingdom (T.35 `B4`: 350+440 Hz dial tone, 400+450 Hz ringback).
    #[value(name = "uk", alias = "gb", alias = "b4")]
    Uk,
    /// Japan (T.35 `00`: 400 Hz dial tone and 16 Hz-modulated ringback).
    #[value(name = "japan", alias = "jp", alias = "00")]
    Japan,
}

impl RegionCode {
    #[allow(dead_code)]
    pub const ALL: [RegionCode; 5] = [
        RegionCode::Usa,
        RegionCode::China,
        RegionCode::Europe,
        RegionCode::Uk,
        RegionCode::Japan,
    ];

    /// ITU-T T.35 2-digit uppercase hexadecimal country code used by `AT+GCI`.
    pub fn code_hex(self) -> &'static str {
        match self {
            RegionCode::Usa => "B5",
            RegionCode::China => "26",
            RegionCode::Europe => "FD",
            RegionCode::Uk => "B4",
            RegionCode::Japan => "00",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RegionCode::Usa => "USA (B5)",
            RegionCode::China => "China (26)",
            RegionCode::Europe => "Europe (FD)",
            RegionCode::Uk => "UK (B4)",
            RegionCode::Japan => "Japan (00)",
        }
    }

    /// Canonical lowercase CLI/profile identifier.
    pub fn cli_name(self) -> &'static str {
        match self {
            RegionCode::Usa => "usa",
            RegionCode::China => "china",
            RegionCode::Europe => "europe",
            RegionCode::Uk => "uk",
            RegionCode::Japan => "japan",
        }
    }

    /// Parse a country name, ISO-like short code, or ITU-T T.35 hex code (`B5`, `26`, `FD`, `B4`, `00`).
    pub fn from_str_or_hex(s: &str) -> Option<Self> {
        let norm = s.trim().to_ascii_uppercase();
        let trimmed = norm.strip_prefix("0X").unwrap_or(&norm);
        match trimmed {
            "USA" | "US" | "B5" | "USA (B5)" => Some(RegionCode::Usa),
            "CHINA" | "CN" | "26" | "CHINA (26)" => Some(RegionCode::China),
            "EUROPE" | "EU" | "ETSI" | "FD" | "EUROPE (FD)" => Some(RegionCode::Europe),
            "UK" | "GB" | "B4" | "UK (B4)" => Some(RegionCode::Uk),
            "JAPAN" | "JP" | "00" | "0" | "JAPAN (00)" => Some(RegionCode::Japan),
            _ => None,
        }
    }
}

/// Parsed & validated TUN IPv4 / MTU configuration ready for interface creation and Loopback NAT.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ValidatedNetworkConfig {
    pub a_local: Ipv4Addr,
    pub a_peer: Ipv4Addr,
    pub b_local: Ipv4Addr,
    pub b_peer: Ipv4Addr,
    pub mtu: u16,
}

/// Normalized runtime configuration passed to the modem engine and GUI.
#[derive(Debug, Clone)]
pub struct AppConfig {
    pub is_loopback: bool,
    pub node_role: NodeRole,
    pub local_ip: String,
    pub peer_ip: String,
    pub node_b_local_ip: String,
    pub node_b_peer_ip: String,
    pub preset: ModemPreset,
    pub duplex: DuplexMode,
    pub preferred_output_device: Option<String>,
    pub preferred_input_device: Option<String>,
    pub explicit_audio_selection: bool,
    pub monitor_enabled: bool,
    pub monitor_volume: f32,
    pub rx_gain: f32,
    pub rx_agc: bool,
    pub echo_blank_ms: u32,
    pub handshake_style: HandshakeStyle,
    pub virtual_wire: bool,
    pub snr_db: f32,
    pub pstn_filter: bool,
    pub voip_g711: bool,
    pub room_echo_enabled: bool,
    pub room_echo_delay_ms: f32,
    pub no_tun: bool,
    pub filter_multicast: bool,
    pub mtu: u16,
    pub headless: bool,
    pub stats_interval_secs: u64,
    pub auto_redial: bool,
    pub headless_stdin: bool,
    pub fallback_font: Option<PathBuf>,
    pub system_font_fallback: bool,
    pub auto_connect: bool,
    /// Phone number dialed via ITU-T Q.23 DTMF or 10 PPS pulse dialing (default `1145141919`).
    pub dial_number: String,
    /// Regional PSTN tone homologation preset (`AT+GCI`).
    pub region: RegionCode,
    /// Use 10 PPS rotary pulse dialing (`ATDP`) instead of DTMF (`ATDT`).
    pub pulse_dial: bool,
    /// Hayes S8 register: dial pause duration for `,` modifier in seconds (`0..=60`, default `2`).
    pub s8_pause_secs: u8,
    /// Hayes S10 register: lost-carrier disconnect delay in tenths of a second (default `14` = 1.4 s; `0` disables).
    pub carrier_loss_ds: u8,
    /// Hayes S11 register: DTMF tone duration in milliseconds (`40..=200`, default `68`).
    pub dtmf_duration_ms: u32,
    /// Hayes S7 register: wait time for carrier after dialing in seconds (`3..=90`, default `15`).
    pub carrier_wait_secs: u32,
    /// Enable ITU-T V.42 LAPM link-layer sliding-window ARQ error control (`AT&Q5`).
    pub v42_enabled: bool,
    /// Enable ITU-T V.42bis sliding-window LZ77 data compression (`AT%C1`).
    pub v42bis_enabled: bool,
    /// Enable V.X2 Dynamic Seamless Rate Adaptation (`AT+SRA=1`).
    pub sra_enabled: bool,
    /// Optional local bind address for native UDP PCM audio transport.
    pub audio_udp_bind: Option<String>,
    /// Optional remote peer address for native UDP PCM audio transport.
    pub audio_udp_peer: Option<String>,
    /// Use 8 kHz G.711 mu-law payload encoding over UDP audio transport.
    pub udp_g711: bool,
    /// Optional external helper command for raw 48 kHz PCM stdin/stdout audio piping.
    pub audio_exec: Option<String>,
    /// Optional output WAV file path for recording stereo TX/RX modem audio.
    pub record_wav: Option<PathBuf>,
    /// Optional TCP bind address for external Hayes AT command control.
    pub at_tcp: Option<String>,
    /// Optional Unix PTY symlink path for external serial terminal AT control.
    pub pty_path: Option<PathBuf>,
    /// Whether to load the persisted user profile (`profile.ini`) on startup (`!cli.no_profile`).
    pub load_profile: bool,
}

fn parse_valid_unicast_ipv4(label: &str, raw: &str) -> Result<Ipv4Addr, String> {
    let trimmed = raw.trim();
    let ip: Ipv4Addr = trimmed
        .parse()
        .map_err(|_| format!("Invalid {} '{}': expected IPv4 address", label, trimmed))?;
    if ip.is_unspecified() {
        return Err(format!("{} cannot be 0.0.0.0 (unspecified)", label));
    }
    if ip.is_broadcast() {
        return Err(format!("{} cannot be 255.255.255.255 (broadcast)", label));
    }
    if ip.is_multicast() {
        return Err(format!("{} '{}' cannot be a multicast address", label, ip));
    }
    Ok(ip)
}

impl AppConfig {
    pub fn from_cli(cli: CliArgs) -> Self {
        let (is_loopback, node_role, local_ip, peer_ip, node_b_local_ip, node_b_peer_ip) =
            match cli.command {
                None => (
                    true,
                    NodeRole::Caller,
                    "10.66.0.1".to_string(),
                    "10.66.0.2".to_string(),
                    "10.66.1.1".to_string(),
                    "10.66.1.2".to_string(),
                ),
                Some(ModeCommand::Loopback {
                    local_ip,
                    peer_ip,
                    node_b_local_ip,
                    node_b_peer_ip,
                }) => (
                    true,
                    NodeRole::Caller,
                    local_ip.unwrap_or_else(|| "10.66.0.1".to_string()),
                    peer_ip.unwrap_or_else(|| "10.66.0.2".to_string()),
                    node_b_local_ip.unwrap_or_else(|| "10.66.1.1".to_string()),
                    node_b_peer_ip.unwrap_or_else(|| "10.66.1.2".to_string()),
                ),
                Some(ModeCommand::Node {
                    role,
                    local_ip,
                    peer_ip,
                }) => {
                    let (def_local, def_peer) = match role {
                        NodeRole::Caller => ("10.66.0.1", "10.66.0.2"),
                        NodeRole::Answerer => ("10.66.0.2", "10.66.0.1"),
                    };
                    (
                        false,
                        role,
                        local_ip.unwrap_or_else(|| def_local.to_string()),
                        peer_ip.unwrap_or_else(|| def_peer.to_string()),
                        "10.66.1.1".to_string(),
                        "10.66.1.2".to_string(),
                    )
                }
            };

        let duplex = cli.duplex.normalize_for_preset(cli.preset);

        let handshake_style = if cli.no_handshake {
            HandshakeStyle::Off
        } else {
            cli.handshake_style
        };

        let explicit_audio_selection = cli.virtual_wire
            || cli.device.is_some()
            || cli.output_device.is_some()
            || cli.input_device.is_some()
            || cli.audio_udp_bind.is_some()
            || cli.audio_exec.is_some();

        let preferred_output_device = cli.output_device.or_else(|| cli.device.clone());
        let preferred_input_device = cli.input_device.or(cli.device);

        Self {
            is_loopback,
            node_role,
            local_ip,
            peer_ip,
            node_b_local_ip,
            node_b_peer_ip,
            preset: cli.preset,
            duplex,
            preferred_output_device,
            preferred_input_device,
            explicit_audio_selection,
            monitor_enabled: cli.monitor,
            monitor_volume: cli.monitor_volume.clamp(0.0, 1.0),
            rx_gain: cli.rx_gain.clamp(0.25, 8.0),
            rx_agc: if cli.no_rx_agc {
                false
            } else {
                cli.rx_agc || !is_loopback
            },
            echo_blank_ms: cli.echo_blank_ms.clamp(50, 600),
            handshake_style,
            virtual_wire: cli.virtual_wire,
            snr_db: cli.snr_db.clamp(0.0, 60.0),
            pstn_filter: cli.pstn_filter,
            voip_g711: cli.voip_g711,
            room_echo_enabled: cli.room_echo,
            room_echo_delay_ms: cli.room_echo_delay_ms.clamp(0.0, 80.0),
            no_tun: cli.no_tun,
            filter_multicast: !cli.no_filter,
            mtu: cli.mtu.clamp(256, 1500),
            headless: cli.headless,
            stats_interval_secs: cli.stats_interval,
            auto_redial: cli.auto_redial,
            headless_stdin: !cli.no_stdin,
            fallback_font: cli.fallback_font,
            system_font_fallback: !cli.no_system_font_fallback || cli.system_font_fallback,
            auto_connect: cli.auto_connect || cli.headless,
            dial_number: cli.dial_number,
            region: cli.region,
            pulse_dial: cli.pulse_dial,
            s8_pause_secs: 2,
            carrier_loss_ds: 14,
            dtmf_duration_ms: cli.dtmf_ms.clamp(40, 200),
            carrier_wait_secs: cli.carrier_wait_secs.clamp(3, 90),
            v42_enabled: !cli.no_v42,
            v42bis_enabled: !cli.no_v42bis,
            sra_enabled: !cli.no_sra,
            audio_udp_bind: cli.audio_udp_bind,
            audio_udp_peer: cli.audio_udp_peer,
            udp_g711: cli.udp_g711,
            audio_exec: cli.audio_exec,
            record_wav: cli.record_wav,
            at_tcp: cli.at_tcp,
            pty_path: cli.pty,
            load_profile: !cli.no_profile,
        }
    }

    /// Validate configured IPv4 addresses and MTU bounds before opening TUN interfaces or dialing.
    pub fn validate_network(&self) -> Result<ValidatedNetworkConfig, String> {
        if !(256..=1500).contains(&self.mtu) {
            return Err(format!("MTU {} out of valid range (256..=1500)", self.mtu));
        }

        let a_local_label = if self.is_loopback {
            "Node A local IP"
        } else {
            "Local IP"
        };
        let a_peer_label = if self.is_loopback {
            "Node A peer IP"
        } else {
            "Peer IP"
        };

        let a_local = parse_valid_unicast_ipv4(a_local_label, &self.local_ip)?;
        let a_peer = parse_valid_unicast_ipv4(a_peer_label, &self.peer_ip)?;
        if a_local == a_peer {
            return Err(format!(
                "{} and {} must differ ({})",
                a_local_label, a_peer_label, a_local
            ));
        }

        if self.is_loopback {
            let b_local = parse_valid_unicast_ipv4("Node B local IP", &self.node_b_local_ip)?;
            let b_peer = parse_valid_unicast_ipv4("Node B peer IP", &self.node_b_peer_ip)?;
            if b_local == b_peer {
                return Err(format!(
                    "Node B local IP and Node B peer IP must differ ({})",
                    b_local
                ));
            }
            if b_local == a_local
                || b_local == a_peer
                || b_peer == a_local
                || b_peer == a_peer
            {
                return Err(
                    "Loopback Node A and Node B IPv4 addresses must not overlap".to_string(),
                );
            }
            Ok(ValidatedNetworkConfig {
                a_local,
                a_peer,
                b_local,
                b_peer,
                mtu: self.mtu,
            })
        } else {
            let b_local = parse_valid_unicast_ipv4("Node B local IP", &self.node_b_local_ip)
                .unwrap_or(Ipv4Addr::new(10, 66, 1, 1));
            let b_peer = parse_valid_unicast_ipv4("Node B peer IP", &self.node_b_peer_ip)
                .unwrap_or(Ipv4Addr::new(10, 66, 1, 2));
            Ok(ValidatedNetworkConfig {
                a_local,
                a_peer,
                b_local,
                b_peer,
                mtu: self.mtu,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_default_is_gui_loopback() {
        let cli = CliArgs::parse_from(["modem-tun"]);
        assert!(!cli.list_devices);
        assert!(!cli.headless);
        assert!(!cli.room_echo);
        assert_eq!(cli.room_echo_delay_ms, 18.0);
        assert!(!cli.no_rx_agc);
        assert_eq!(cli.dtmf_ms, 68);
        assert_eq!(cli.carrier_wait_secs, 15);
        assert_eq!(cli.stats_interval, 5);
        assert!(!cli.auto_redial);
        assert!(!cli.no_stdin);

        let cfg = AppConfig::from_cli(cli);
        assert!(cfg.is_loopback);
        assert_eq!(cfg.node_role, NodeRole::Caller);
        assert!(!cfg.headless);
        assert!(!cfg.virtual_wire);
        assert!(!cfg.explicit_audio_selection);
        assert!(!cfg.rx_agc);
        assert_eq!(cfg.local_ip, "10.66.0.1");
        assert_eq!(cfg.peer_ip, "10.66.0.2");
        assert_eq!(cfg.node_b_local_ip, "10.66.1.1");
        assert_eq!(cfg.node_b_peer_ip, "10.66.1.2");
        assert_eq!(cfg.mtu, 576);
        assert_eq!(cfg.dtmf_duration_ms, 68);
        assert_eq!(cfg.carrier_wait_secs, 15);
        assert_eq!(cfg.stats_interval_secs, 5);
        assert!(!cfg.auto_redial);
        assert!(cfg.headless_stdin);
        assert!(cfg.validate_network().is_ok());
    }

    #[test]
    fn cli_parses_all_new_flags() {
        let cli = CliArgs::parse_from([
            "modem-tun",
            "--list-devices",
            "--headless",
            "--virtual-wire",
            "--room-echo",
            "--room-echo-delay-ms",
            "32.5",
            "--no-rx-agc",
            "--dtmf-ms",
            "120",
            "--carrier-wait-secs",
            "45",
            "--stats-interval",
            "2",
            "--auto-redial",
            "--no-stdin",
            "loopback",
            "--local-ip",
            "192.168.10.1",
            "--peer-ip",
            "192.168.10.2",
            "--node-b-local-ip",
            "192.168.20.1",
            "--node-b-peer-ip",
            "192.168.20.2",
        ]);
        assert!(cli.list_devices);

        let cfg = AppConfig::from_cli(cli);
        assert!(cfg.is_loopback);
        assert!(cfg.headless);
        assert!(cfg.auto_connect);
        assert!(cfg.virtual_wire);
        assert!(cfg.explicit_audio_selection);
        assert!(cfg.room_echo_enabled);
        assert!((cfg.room_echo_delay_ms - 32.5).abs() < 1e-4);
        assert!(!cfg.rx_agc);
        assert_eq!(cfg.dtmf_duration_ms, 120);
        assert_eq!(cfg.carrier_wait_secs, 45);
        assert_eq!(cfg.stats_interval_secs, 2);
        assert!(cfg.auto_redial);
        assert!(!cfg.headless_stdin);
        assert_eq!(cfg.local_ip, "192.168.10.1");
        assert_eq!(cfg.peer_ip, "192.168.10.2");
        assert_eq!(cfg.node_b_local_ip, "192.168.20.1");
        assert_eq!(cfg.node_b_peer_ip, "192.168.20.2");

        let net = cfg.validate_network().expect("valid custom loopback IPs");
        assert_eq!(net.a_local, Ipv4Addr::new(192, 168, 10, 1));
        assert_eq!(net.a_peer, Ipv4Addr::new(192, 168, 10, 2));
        assert_eq!(net.b_local, Ipv4Addr::new(192, 168, 20, 1));
        assert_eq!(net.b_peer, Ipv4Addr::new(192, 168, 20, 2));
        assert_eq!(net.mtu, 576);
    }

    #[test]
    fn cli_node_no_rx_agc_and_clamping() {
        let cli_default_node = CliArgs::parse_from(["modem-tun", "node", "--role", "answerer"]);
        let cfg_default = AppConfig::from_cli(cli_default_node);
        assert!(!cfg_default.is_loopback);
        assert_eq!(cfg_default.node_role, NodeRole::Answerer);
        assert!(cfg_default.rx_agc);
        assert_eq!(cfg_default.local_ip, "10.66.0.2");
        assert_eq!(cfg_default.peer_ip, "10.66.0.1");
        assert!(!cfg_default.explicit_audio_selection);

        let cli_clamped = CliArgs::parse_from([
            "modem-tun",
            "--no-rx-agc",
            "--room-echo-delay-ms",
            "250.0",
            "--dtmf-ms",
            "10",
            "--carrier-wait-secs",
            "500",
            "--output-device",
            "Speakers",
            "node",
        ]);
        let cfg_clamped = AppConfig::from_cli(cli_clamped);
        assert!(!cfg_clamped.rx_agc);
        assert_eq!(cfg_clamped.room_echo_delay_ms, 80.0);
        assert_eq!(cfg_clamped.dtmf_duration_ms, 40);
        assert_eq!(cfg_clamped.carrier_wait_secs, 90);
        assert!(cfg_clamped.explicit_audio_selection);
    }

    #[test]
    fn validate_network_rejects_bad_and_colliding_ips() {
        let base = AppConfig::from_cli(CliArgs::parse_from(["modem-tun"]));

        // Unparseable IPv4.
        let mut bad = base.clone();
        bad.local_ip = "10.66.0.999".to_string();
        assert!(bad.validate_network().is_err());

        // Unspecified 0.0.0.0.
        let mut unspec = base.clone();
        unspec.peer_ip = "0.0.0.0".to_string();
        assert!(unspec.validate_network().is_err());

        // Broadcast 255.255.255.255.
        let mut bcast = base.clone();
        bcast.node_b_local_ip = "255.255.255.255".to_string();
        assert!(bcast.validate_network().is_err());

        // Self-loop a_local == a_peer.
        let mut self_a = base.clone();
        self_a.peer_ip = self_a.local_ip.clone();
        assert!(self_a.validate_network().is_err());

        // Self-loop b_local == b_peer.
        let mut self_b = base.clone();
        self_b.node_b_peer_ip = self_b.node_b_local_ip.clone();
        assert!(self_b.validate_network().is_err());

        // Overlap between Node A and Node B in Loopback mode.
        let mut overlap = base.clone();
        overlap.node_b_local_ip = overlap.peer_ip.clone();
        assert!(overlap.validate_network().is_err());

        // Overlap ignored in Node mode (only a_local / a_peer matter).
        let mut node_cfg = overlap.clone();
        node_cfg.is_loopback = false;
        assert!(node_cfg.validate_network().is_ok());

        // MTU out of bounds.
        let mut low_mtu = base.clone();
        low_mtu.mtu = 200;
        assert!(low_mtu.validate_network().is_err());

        let mut high_mtu = base;
        high_mtu.mtu = 1501;
        assert!(high_mtu.validate_network().is_err());
    }

    #[test]
    fn region_code_metadata_and_parsing() {
        assert_eq!(RegionCode::ALL.len(), 5);
        assert_eq!(RegionCode::Usa.code_hex(), "B5");
        assert_eq!(RegionCode::Usa.label(), "USA (B5)");
        assert_eq!(RegionCode::China.code_hex(), "26");
        assert_eq!(RegionCode::China.label(), "China (26)");
        assert_eq!(RegionCode::Europe.code_hex(), "FD");
        assert_eq!(RegionCode::Europe.label(), "Europe (FD)");
        assert_eq!(RegionCode::Uk.code_hex(), "B4");
        assert_eq!(RegionCode::Uk.label(), "UK (B4)");
        assert_eq!(RegionCode::Japan.code_hex(), "00");
        assert_eq!(RegionCode::Japan.label(), "Japan (00)");

        for &r in &RegionCode::ALL {
            assert_eq!(RegionCode::from_str_or_hex(r.code_hex()), Some(r));
            assert_eq!(RegionCode::from_str_or_hex(r.cli_name()), Some(r));
            assert_eq!(RegionCode::from_str_or_hex(r.label()), Some(r));
        }
        assert_eq!(RegionCode::from_str_or_hex("0x26"), Some(RegionCode::China));
        assert_eq!(RegionCode::from_str_or_hex("eu"), Some(RegionCode::Europe));
        assert_eq!(RegionCode::from_str_or_hex("jp"), Some(RegionCode::Japan));
        assert_eq!(RegionCode::from_str_or_hex("ZZ"), None);
    }

    #[test]
    fn cli_parses_voip_region_transport_bridge_and_profile_flags() {
        let default_cfg = AppConfig::from_cli(CliArgs::parse_from(["modem-tun"]));
        assert!(!default_cfg.voip_g711);
        assert_eq!(default_cfg.region, RegionCode::Usa);
        assert!(!default_cfg.pulse_dial);
        assert_eq!(default_cfg.s8_pause_secs, 2);
        assert_eq!(default_cfg.carrier_loss_ds, 14);
        assert!(default_cfg.load_profile);
        assert!(default_cfg.audio_udp_bind.is_none());
        assert!(default_cfg.audio_udp_peer.is_none());
        assert!(!default_cfg.udp_g711);
        assert!(default_cfg.audio_exec.is_none());
        assert!(default_cfg.record_wav.is_none());
        assert!(default_cfg.at_tcp.is_none());
        assert!(default_cfg.pty_path.is_none());

        let cli = CliArgs::parse_from([
            "modem-tun",
            "--voip-g711",
            "--region",
            "china",
            "--pulse-dial",
            "--audio-udp-bind",
            "127.0.0.1:19401",
            "--audio-udp-peer",
            "127.0.0.1:19402",
            "--udp-g711",
            "--record-wav",
            "/tmp/test_modem.wav",
            "--at-tcp",
            "127.0.0.1:19423",
            "--pty",
            "/tmp/ttyModemTest",
            "--no-profile",
        ]);
        let cfg = AppConfig::from_cli(cli);
        assert!(cfg.voip_g711);
        assert_eq!(cfg.region, RegionCode::China);
        assert!(cfg.pulse_dial);
        assert_eq!(cfg.audio_udp_bind.as_deref(), Some("127.0.0.1:19401"));
        assert_eq!(cfg.audio_udp_peer.as_deref(), Some("127.0.0.1:19402"));
        assert!(cfg.udp_g711);
        assert_eq!(cfg.record_wav, Some(PathBuf::from("/tmp/test_modem.wav")));
        assert_eq!(cfg.at_tcp.as_deref(), Some("127.0.0.1:19423"));
        assert_eq!(cfg.pty_path, Some(PathBuf::from("/tmp/ttyModemTest")));
        assert!(!cfg.load_profile);
        assert!(cfg.explicit_audio_selection);

        let exec_cfg = AppConfig::from_cli(CliArgs::parse_from([
            "modem-tun",
            "--audio-exec",
            "cat",
        ]));
        assert_eq!(exec_cfg.audio_exec.as_deref(), Some("cat"));
        assert!(exec_cfg.explicit_audio_selection);
    }
}
