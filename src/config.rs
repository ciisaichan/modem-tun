//! CLI arguments and runtime configuration types for `modem-tun`.

use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

/// Command-line interface for the `modem-tun` IP-over-Audio dial-up demo.
#[derive(Parser, Debug, Clone)]
#[command(
    name = "modem-tun",
    version,
    about = "Cross-platform IP-over-Audio dial-up & wideband modem (Bell 103 / V.21 / Bell 202 / V.22 / V.22bis / V.29 / V.32 / V.X1 HyperBand)"
)]
pub struct CliArgs {
    /// Operating topology (defaults to single-Mac loopback when omitted).
    #[command(subcommand)]
    pub command: Option<ModeCommand>,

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

    /// Use the in-memory 48 kHz Virtual Wire channel simulator instead of CoreAudio hardware.
    #[arg(long, default_value_t = false, global = true)]
    pub virtual_wire: bool,

    /// Simulated channel SNR in dB when Virtual Wire mode is active (>50 dB disables noise).
    #[arg(long, default_value_t = 28.0, global = true)]
    pub snr_db: f32,

    /// Apply a simulated 300–3400 Hz PSTN analog telephone voiceband filter in Virtual Wire mode.
    #[arg(long, default_value_t = false, global = true)]
    pub pstn_filter: bool,

    /// Dry-run without creating macOS utun interfaces (usable without sudo).
    #[arg(long, default_value_t = false, global = true)]
    pub no_tun: bool,

    /// Disable the macOS multicast/non-unicast IPv4 filter on utun interfaces.
    #[arg(long, default_value_t = false, global = true)]
    pub no_filter: bool,

    /// MTU configured on utun interfaces (576 recommended for dial-up responsiveness).
    #[arg(long, default_value_t = 576, global = true)]
    pub mtu: u16,

    /// Run without opening the Dear ImGui window (logs telemetry to stdout).
    #[arg(long, default_value_t = false, global = true)]
    pub headless: bool,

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
}

#[derive(Subcommand, Debug, Clone)]
pub enum ModeCommand {
    /// Single-Mac dual-utun loopback over BlackHole 2ch (Node A <-> Node B with Loopback NAT).
    Loopback,
    /// Independent single-endpoint mode for two-machine or multi-process operation.
    Node {
        /// Endpoint role (determines stereo channel and FDD frequency band).
        #[arg(long, value_enum, default_value_t = NodeRole::Caller)]
        role: NodeRole,

        /// Local IPv4 address assigned to this node's utun interface.
        #[arg(long)]
        local_ip: Option<String>,

        /// Peer IPv4 address routed through this node's utun interface.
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
    /// Echo-blanked half-duplex on a single shared mono channel (single-band standards: Bell 202 / V.29 / V.32 / V.X1).
    HalfDuplexMono,
}

impl DuplexMode {
    pub const ALL: [DuplexMode; 3] = [
        DuplexMode::StereoSplit,
        DuplexMode::FddMono,
        DuplexMode::HalfDuplexMono,
    ];

    pub fn label(self) -> &'static str {
        match self {
            DuplexMode::StereoSplit => "Stereo Split (4-Wire)",
            DuplexMode::FddMono => "FDD Mono (2-Wire)",
            DuplexMode::HalfDuplexMono => "Half-Duplex Mono (Acoustic)",
        }
    }

    pub fn is_mono(self) -> bool {
        matches!(self, DuplexMode::FddMono | DuplexMode::HalfDuplexMono)
    }

    /// Normalize duplex mode to the valid option for `preset`:
    /// - `StereoSplit` is supported by every standard.
    /// - FDD-capable standards (`Bell 103`, `V.21`, `V.22`, `V.22bis`) use `FddMono` for mono
    ///   (true simultaneous full-duplex via separated frequency bands; half-duplex blanking is redundant).
    /// - Single-band standards (`Bell 202`, `V.29`, `V.32`, `V.X1 HyperBand`) use `HalfDuplexMono` for mono.
    pub fn normalize_for_preset(self, preset: ModemPreset) -> Self {
        match self {
            DuplexMode::StereoSplit => DuplexMode::StereoSplit,
            DuplexMode::FddMono if !preset.supports_fdd_mono() => DuplexMode::HalfDuplexMono,
            DuplexMode::HalfDuplexMono if preset.supports_fdd_mono() => DuplexMode::FddMono,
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

/// Adaptive modulation & bandwidth gear tiers negotiated by `V.X1 HyperBand v1.0`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Vx1Tier {
    /// Emergency voiceband fallback when line cutoff < 10.5 kHz (e.g. PSTN 300-3400 Hz filter ON).
    VbPstn4800,
    /// Robust wideband fallback: 8,000 Bd QPSK (1.8-11.0 kHz), 16,000 bps.
    T1Robust16k,
    /// Wideband 16-QAM: 8,000 Bd 16-Square QAM (1.8-11.0 kHz), 32,000 bps.
    T2Wide32k,
    /// Hi-Fi 32-QAM: 12,000 Bd 32-Cross QAM (2.7-16.5 kHz), 60,000 bps.
    T3HiFi60k,
    /// Full 44.1 kHz passband Turbo 32-QAM: 16,000 Bd 32-Cross QAM (1.4-19.8 kHz), 80,000 bps.
    T4Turbo80k,
}

impl Vx1Tier {
    #[allow(dead_code)]
    pub const ALL: [Vx1Tier; 5] = [
        Vx1Tier::T4Turbo80k,
        Vx1Tier::T3HiFi60k,
        Vx1Tier::T2Wide32k,
        Vx1Tier::T1Robust16k,
        Vx1Tier::VbPstn4800,
    ];

    pub fn code(self) -> &'static str {
        match self {
            Vx1Tier::T4Turbo80k => "T4",
            Vx1Tier::T3HiFi60k => "T3",
            Vx1Tier::T2Wide32k => "T2",
            Vx1Tier::T1Robust16k => "T1",
            Vx1Tier::VbPstn4800 => "VB",
        }
    }

    pub fn from_code(s: &str) -> Option<Self> {
        match s.trim() {
            "T4" => Some(Vx1Tier::T4Turbo80k),
            "T3" => Some(Vx1Tier::T3HiFi60k),
            "T2" => Some(Vx1Tier::T2Wide32k),
            "T1" => Some(Vx1Tier::T1Robust16k),
            "VB" => Some(Vx1Tier::VbPstn4800),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Vx1Tier::T4Turbo80k => "VX1-T4 80k 32-QAM",
            Vx1Tier::T3HiFi60k => "VX1-T3 60k 32-QAM",
            Vx1Tier::T2Wide32k => "VX1-T2 32k 16-QAM",
            Vx1Tier::T1Robust16k => "VX1-T1 16k QPSK",
            Vx1Tier::VbPstn4800 => "VX1-VB 4.8k PSTN",
        }
    }

    pub fn bitrate_bps(self) -> u32 {
        match self {
            Vx1Tier::T4Turbo80k => 80_000,
            Vx1Tier::T3HiFi60k => 60_000,
            Vx1Tier::T2Wide32k => 32_000,
            Vx1Tier::T1Robust16k => 16_000,
            Vx1Tier::VbPstn4800 => 4_800,
        }
    }

    #[allow(dead_code)]
    pub fn baud_rate(self) -> u32 {
        match self {
            Vx1Tier::T4Turbo80k => 16_000,
            Vx1Tier::T3HiFi60k => 12_000,
            Vx1Tier::T2Wide32k | Vx1Tier::T1Robust16k => 8_000,
            Vx1Tier::VbPstn4800 => 2_400,
        }
    }
}

/// Authentic historical PSTN dial-up standards plus the modern wideband `V.X1 HyperBand v1.0`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum ModemPreset {
    /// Bell 103 (1962): 300 bps FDD BFSK (1070/1270 Hz & 2025/2225 Hz).
    #[value(name = "bell103")]
    Bell103,
    /// ITU-T V.21 (1964): 300 bps FDD BFSK (980/1180 Hz & 1650/1850 Hz).
    #[value(name = "v21")]
    V21,
    /// Bell 202 (1976): 1200 bps BFSK (1200/2200 Hz, APRS / minimodem 1200).
    #[value(name = "bell202")]
    Bell202,
    /// ITU-T V.22 (1980): 1200 bps FDD 4-DPSK (600 Bd, 1200/2400 Hz, RRC alpha=0.75).
    #[value(name = "v22")]
    V22,
    /// ITU-T V.22bis (1984): 2400 bps FDD 16-QAM (600 Bd, 1200/2400 Hz, RRC alpha=0.75).
    #[value(name = "v22bis")]
    V22bis,
    /// ITU-T V.32 (4800): 4800 bps QPSK (2400 Bd, 1800 Hz, RRC alpha=0.15).
    #[value(name = "v32-4800")]
    V32_4800,
    /// ITU-T V.29 (1976): 9600 bps 16-Star QAM (2400 Bd, 1700 Hz, RRC alpha=0.15).
    #[value(name = "v29-9600")]
    V29_9600,
    /// ITU-T V.32 (9600): 9600 bps 16-QAM (2400 Bd, 1800 Hz, RRC alpha=0.15).
    #[value(name = "v32-9600")]
    V32_9600,
    /// V.X1 HyperBand v1.0 (Modern 44.1 kHz PC Audio): up to 80,000 bps adaptive 32-Cross QAM (1.4-19.8 kHz).
    #[value(name = "vx1")]
    Vx1HyperBand,
}

impl ModemPreset {
    pub const ALL: [ModemPreset; 9] = [
        ModemPreset::Bell103,
        ModemPreset::V21,
        ModemPreset::Bell202,
        ModemPreset::V22,
        ModemPreset::V22bis,
        ModemPreset::V32_4800,
        ModemPreset::V29_9600,
        ModemPreset::V32_9600,
        ModemPreset::Vx1HyperBand,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ModemPreset::Bell103 => "Bell 103 (300 bps BFSK)",
            ModemPreset::V21 => "V.21 (300 bps BFSK)",
            ModemPreset::Bell202 => "Bell 202 (1200 bps BFSK)",
            ModemPreset::V22 => "V.22 (1200 bps 4-DPSK)",
            ModemPreset::V22bis => "V.22bis (2400 bps 16-QAM)",
            ModemPreset::V32_4800 => "V.32 (4800 bps QPSK)",
            ModemPreset::V29_9600 => "V.29 (9600 bps 16-Star)",
            ModemPreset::V32_9600 => "V.32 (9600 bps 16-QAM)",
            ModemPreset::Vx1HyperBand => "V.X1 HyperBand (80k 32-QAM)",
        }
    }

    pub fn bitrate_bps(self) -> u32 {
        match self {
            ModemPreset::Bell103 | ModemPreset::V21 => 300,
            ModemPreset::Bell202 | ModemPreset::V22 => 1200,
            ModemPreset::V22bis => 2400,
            ModemPreset::V32_4800 => 4800,
            ModemPreset::V29_9600 | ModemPreset::V32_9600 => 9600,
            ModemPreset::Vx1HyperBand => 80_000,
        }
    }

    #[allow(dead_code)]
    pub fn baud_rate(self) -> u32 {
        match self {
            ModemPreset::Bell103 | ModemPreset::V21 => 300,
            ModemPreset::V22 | ModemPreset::V22bis => 600,
            ModemPreset::Bell202 => 1200,
            ModemPreset::V32_4800 | ModemPreset::V29_9600 | ModemPreset::V32_9600 => 2400,
            ModemPreset::Vx1HyperBand => 16_000,
        }
    }

    pub fn is_fsk(self) -> bool {
        matches!(
            self,
            ModemPreset::Bell103 | ModemPreset::V21 | ModemPreset::Bell202
        )
    }

    pub fn is_wideband(self) -> bool {
        matches!(self, ModemPreset::Vx1HyperBand)
    }

    /// True for standards that natively divide Caller/Answerer into non-overlapping FDD bands.
    pub fn supports_fdd_mono(self) -> bool {
        matches!(
            self,
            ModemPreset::Bell103 | ModemPreset::V21 | ModemPreset::V22 | ModemPreset::V22bis
        )
    }
}

/// Normalized runtime configuration passed to the modem engine and GUI.
#[derive(Debug, Clone)]
pub struct AppConfig {
    pub is_loopback: bool,
    pub node_role: NodeRole,
    pub local_ip: String,
    pub peer_ip: String,
    pub preset: ModemPreset,
    pub duplex: DuplexMode,
    pub preferred_output_device: Option<String>,
    pub preferred_input_device: Option<String>,
    pub monitor_enabled: bool,
    pub monitor_volume: f32,
    pub rx_gain: f32,
    pub rx_agc: bool,
    pub echo_blank_ms: u32,
    pub handshake_style: HandshakeStyle,
    pub virtual_wire: bool,
    pub snr_db: f32,
    pub pstn_filter: bool,
    pub no_tun: bool,
    pub filter_multicast: bool,
    pub mtu: u16,
    pub headless: bool,
    pub fallback_font: Option<PathBuf>,
    pub system_font_fallback: bool,
    pub auto_connect: bool,
}

impl AppConfig {
    pub fn from_cli(cli: CliArgs) -> Self {
        let (is_loopback, node_role, local_ip, peer_ip) = match cli.command {
            None | Some(ModeCommand::Loopback) => (
                true,
                NodeRole::Caller,
                "10.66.0.1".to_string(),
                "10.66.0.2".to_string(),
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
                )
            }
        };

        let duplex = cli.duplex.normalize_for_preset(cli.preset);

        let handshake_style = if cli.no_handshake {
            HandshakeStyle::Off
        } else {
            cli.handshake_style
        };

        let preferred_output_device = cli.output_device.or_else(|| cli.device.clone());
        let preferred_input_device = cli.input_device.or(cli.device);

        Self {
            is_loopback,
            node_role,
            local_ip,
            peer_ip,
            preset: cli.preset,
            duplex,
            preferred_output_device,
            preferred_input_device,
            monitor_enabled: cli.monitor,
            monitor_volume: cli.monitor_volume.clamp(0.0, 1.0),
            rx_gain: cli.rx_gain.clamp(0.25, 8.0),
            rx_agc: cli.rx_agc || !is_loopback,
            echo_blank_ms: cli.echo_blank_ms.clamp(50, 600),
            handshake_style,
            virtual_wire: cli.virtual_wire,
            snr_db: cli.snr_db.clamp(0.0, 60.0),
            pstn_filter: cli.pstn_filter,
            no_tun: cli.no_tun,
            filter_multicast: !cli.no_filter,
            mtu: cli.mtu.clamp(256, 1500),
            headless: cli.headless,
            fallback_font: cli.fallback_font,
            system_font_fallback: !cli.no_system_font_fallback || cli.system_font_fallback,
            auto_connect: cli.auto_connect || cli.headless,
        }
    }
}
