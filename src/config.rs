//! CLI arguments and runtime configuration types for `modem-tun`.

use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

/// Command-line interface for the `modem-tun` IP-over-Audio dial-up demo.
#[derive(Parser, Debug, Clone)]
#[command(
    name = "modem-tun",
    version,
    about = "IP-over-Audio dial-up modem demo for macOS (utun + CPFSK + BlackHole + Dear ImGui)"
)]
pub struct CliArgs {
    /// Operating topology (defaults to single-Mac loopback when omitted).
    #[command(subcommand)]
    pub command: Option<ModeCommand>,

    /// Modulation and bitrate preset.
    #[arg(long, value_enum, default_value_t = ModemPreset::Turbo4800, global = true)]
    pub preset: ModemPreset,

    /// Full-duplex channel isolation strategy.
    #[arg(long, value_enum, default_value_t = DuplexMode::StereoSplit, global = true)]
    pub duplex: DuplexMode,

    /// Preferred CoreAudio device name substring (defaults to auto-detecting BlackHole 2ch).
    #[arg(long, global = true)]
    pub device: Option<String>,

    /// Enable low-volume speaker monitoring so modulated chirps are audible live.
    #[arg(long, default_value_t = false, global = true)]
    pub monitor: bool,

    /// Speaker monitor gain in range 0.0..=1.0.
    #[arg(long, default_value_t = 0.18, global = true)]
    pub monitor_volume: f32,

    /// Disable the retro dial-up handshake sound when connecting.
    #[arg(long, default_value_t = false, global = true)]
    pub no_handshake: bool,

    /// Use the in-memory 48 kHz Virtual Wire channel simulator instead of CoreAudio hardware.
    #[arg(long, default_value_t = false, global = true)]
    pub virtual_wire: bool,

    /// Simulated channel SNR in dB when Virtual Wire mode is active (>50 dB disables noise).
    #[arg(long, default_value_t = 28.0, global = true)]
    pub snr_db: f32,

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

    /// Auto-detect a standard macOS system font and merge it as fallback into ImGui's default font.
    #[arg(long, default_value_t = false, global = true)]
    pub system_font_fallback: bool,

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
            NodeRole::Caller => "Caller (Originate)",
            NodeRole::Answerer => "Answerer (Callee)",
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum DuplexMode {
    /// Stereo channel isolation: Caller TX=Ch0/RX=Ch1, Answerer TX=Ch1/RX=Ch0 (ideal for BlackHole 2ch).
    StereoSplit,
    /// Frequency-Division Duplex on a single shared mono channel (Bell 103 style, works over air).
    FddMono,
}

impl DuplexMode {
    pub const ALL: [DuplexMode; 2] = [DuplexMode::StereoSplit, DuplexMode::FddMono];

    pub fn label(self) -> &'static str {
        match self {
            DuplexMode::StereoSplit => "Stereo Split (Ch0 / Ch1)",
            DuplexMode::FddMono => "FDD Mono (Dual-Band)",
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum ModemPreset {
    /// 300 bps BFSK (1960s Bell 103 acoustic coupler vibe).
    Retro300,
    /// 1200 bps BFSK (1980s Bell 202 / V.23 vibe).
    Classic1200,
    /// 2400 bps BFSK (fast binary FSK).
    Fast2400,
    /// 4800 bps 4-FSK (default balanced dial-up experience).
    Turbo4800,
    /// 9600 bps 4-FSK (high-speed digital virtual cable mode, Stereo Split only).
    Hyper9600,
}

impl ModemPreset {
    pub const ALL: [ModemPreset; 5] = [
        ModemPreset::Retro300,
        ModemPreset::Classic1200,
        ModemPreset::Fast2400,
        ModemPreset::Turbo4800,
        ModemPreset::Hyper9600,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ModemPreset::Retro300 => "retro-300 (300 bps BFSK)",
            ModemPreset::Classic1200 => "classic-1200 (1200 bps BFSK)",
            ModemPreset::Fast2400 => "fast-2400 (2400 bps BFSK)",
            ModemPreset::Turbo4800 => "turbo-4800 (4800 bps 4-FSK)",
            ModemPreset::Hyper9600 => "hyper-9600 (9600 bps 4-FSK)",
        }
    }

    pub fn bitrate_bps(self) -> u32 {
        match self {
            ModemPreset::Retro300 => 300,
            ModemPreset::Classic1200 => 1200,
            ModemPreset::Fast2400 => 2400,
            ModemPreset::Turbo4800 => 4800,
            ModemPreset::Hyper9600 => 9600,
        }
    }

    pub fn baud_rate(self) -> u32 {
        match self {
            ModemPreset::Retro300 => 300,
            ModemPreset::Classic1200 => 1200,
            ModemPreset::Fast2400 => 2400,
            ModemPreset::Turbo4800 => 2400,
            ModemPreset::Hyper9600 => 4800,
        }
    }

    pub fn bits_per_symbol(self) -> usize {
        match self {
            ModemPreset::Retro300 | ModemPreset::Classic1200 | ModemPreset::Fast2400 => 1,
            ModemPreset::Turbo4800 | ModemPreset::Hyper9600 => 2,
        }
    }

    pub fn supports_fdd_mono(self) -> bool {
        !matches!(self, ModemPreset::Hyper9600)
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
    pub preferred_device: Option<String>,
    pub monitor_enabled: bool,
    pub monitor_volume: f32,
    pub handshake_enabled: bool,
    pub virtual_wire: bool,
    pub snr_db: f32,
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

        let mut duplex = cli.duplex;
        if duplex == DuplexMode::FddMono && !cli.preset.supports_fdd_mono() {
            duplex = DuplexMode::StereoSplit;
        }

        Self {
            is_loopback,
            node_role,
            local_ip,
            peer_ip,
            preset: cli.preset,
            duplex,
            preferred_device: cli.device,
            monitor_enabled: cli.monitor,
            monitor_volume: cli.monitor_volume.clamp(0.0, 1.0),
            handshake_enabled: !cli.no_handshake,
            virtual_wire: cli.virtual_wire,
            snr_db: cli.snr_db.clamp(0.0, 60.0),
            no_tun: cli.no_tun,
            filter_multicast: !cli.no_filter,
            mtu: cli.mtu.clamp(256, 1500),
            headless: cli.headless,
            fallback_font: cli.fallback_font,
            system_font_fallback: cli.system_font_fallback,
            auto_connect: cli.auto_connect || cli.headless,
        }
    }
}
