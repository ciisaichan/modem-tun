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

    /// Phone number dialed during the DTMF handshake (configurable live via `ATDT <num>`).
    #[arg(long, default_value = "1145141919", global = true)]
    pub dial_number: String,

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
    /// Echo-blanked half-duplex on a single shared mono channel (single-band standards: Bell 202 / V.29 / V.32 / V.X1 / V.X2).
    HalfDuplexMono,
    /// True 2-wire simultaneous full-duplex mono using PBFDAF-MDF Adaptive Acoustic Echo Cancellation (V.32 / V.X1 / V.X2).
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
            DuplexMode::AecFullDuplexMono => "AEC Full-Duplex Mono (2-Wire)",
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

/// Adaptive modulation & bandwidth gear tiers negotiated by `V.X1 HyperBand v1.0`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Vx1Tier {
    /// Emergency voiceband fallback when line cutoff < 10.5 kHz (e.g. PSTN 300-3400 Hz filter ON).
    VbPstn4800,
    /// Robust wideband fallback: 8,000 Bd QPSK (1.8-11.0 kHz), 16,000 bps.
    T1Robust16k,
    /// Wideband 16-QAM: 8,000 Bd 16-Square QAM (1.4-10.6 kHz), 32,000 bps.
    T2Wide32k,
    /// Hi-Fi 32-QAM: 12,000 Bd 32-Cross QAM (1.1-14.9 kHz), 60,000 bps.
    T3HiFi60k,
    /// Full 44.1 kHz passband Turbo 32-QAM: 16,000 Bd 32-Cross QAM (0.8-19.2 kHz), 80,000 bps.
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

/// Systematic Quasi-Cyclic LDPC code rates used by `V.X2 HyperOFDM v2.0`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LdpcRate {
    /// Rate 3/4 (`N=1152, K=864, M=288`, ~6 dB coding gain for noisy / acoustic / PSTN links).
    Rate3_4,
    /// Rate 5/6 (`N=1152, K=960, M=192`, ~5 dB coding gain for Hi-Fi 64-QAM links).
    Rate5_6,
    /// Rate 7/8 (`N=1536, K=1344, M=192`, ~4 dB coding gain for ultra-fast 256/1024-QAM links).
    Rate7_8,
}

impl LdpcRate {
    pub fn label(self) -> &'static str {
        match self {
            LdpcRate::Rate7_8 => "7/8",
            LdpcRate::Rate5_6 => "5/6",
            LdpcRate::Rate3_4 => "3/4",
        }
    }

    pub fn code_char(self) -> char {
        match self {
            LdpcRate::Rate7_8 => '7',
            LdpcRate::Rate5_6 => '5',
            LdpcRate::Rate3_4 => '3',
        }
    }

    pub fn from_code_char(c: char) -> Option<Self> {
        match c {
            '7' => Some(LdpcRate::Rate7_8),
            '5' => Some(LdpcRate::Rate5_6),
            '3' => Some(LdpcRate::Rate3_4),
            _ => None,
        }
    }

    pub fn ratio(self) -> f32 {
        match self {
            LdpcRate::Rate7_8 => 7.0 / 8.0,
            LdpcRate::Rate5_6 => 5.0 / 6.0,
            LdpcRate::Rate3_4 => 3.0 / 4.0,
        }
    }
}

/// Inclusive FFT bin ranges (`k * 93.75 Hz` at 48 kHz, `N=512`) for the 8 `V.X2 HyperOFDM` subbands.
pub const VX2_SUBBANDS: [(usize, usize); 8] = [
    (4, 35),    // SB0: 0.38 - 3.28 kHz (PSTN voiceband)
    (36, 63),   // SB1: 3.38 - 5.91 kHz
    (64, 91),   // SB2: 6.00 - 8.53 kHz
    (92, 119),  // SB3: 8.63 - 11.16 kHz
    (120, 147), // SB4: 11.25 - 13.78 kHz
    (148, 175), // SB5: 13.88 - 16.41 kHz
    (176, 211), // SB6: 16.50 - 19.78 kHz (44.1 kHz upper edge)
    (212, 231), // SB7: 19.88 - 21.66 kHz (48 kHz extended band)
];

/// Fixed 12 comb pilot FFT bin indices spanning all 8 subbands (2 inside SB0 for PSTN SCO tracking).
pub const VX2_PILOT_BINS: [usize; 12] = [10, 28, 46, 66, 86, 106, 126, 146, 166, 186, 206, 224];

/// Negotiated 8-subband bit-loading, LDPC rate, and cyclic prefix profile for `V.X2 HyperOFDM v2.0`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Vx2Profile {
    /// Bits per subcarrier for each of the 8 subbands (`0, 2, 4, 6, 8, or 10`).
    pub subband_bits: [u8; 8],
    pub ldpc_rate: LdpcRate,
    /// Cyclic prefix length in samples (`24`, `32`, `64`, or `96` at 48 kHz).
    pub cp_len: usize,
}

impl Vx2Profile {
    /// Peak 48 kHz clean profile: all 8 subbands at 1024-QAM + LDPC 7/8 (~169.3k net / 193.4k raw).
    pub fn turbo_48k_1024qam() -> Self {
        Self {
            subband_bits: [10; 8],
            ldpc_rate: LdpcRate::Rate7_8,
            cp_len: 24,
        }
    }

    /// Clean 44.1 kHz profile: SB0..SB6 (0.38-19.78 kHz) at 1024-QAM + LDPC 7/8 (~152.1k net / 173.8k raw).
    #[allow(dead_code)]
    pub fn clean_44k_1024qam() -> Self {
        Self {
            subband_bits: [10, 10, 10, 10, 10, 10, 10, 0],
            ldpc_rate: LdpcRate::Rate7_8,
            cp_len: 32,
        }
    }

    /// Ultra-robust QPSK-OFDM profile used for handshake capability exchange (`SB0..SB6` or `SB0`).
    pub fn robust_control(wideband: bool) -> Self {
        Self {
            subband_bits: if wideband {
                [2, 2, 2, 2, 2, 2, 0, 0]
            } else {
                [2, 0, 0, 0, 0, 0, 0, 0]
            },
            ldpc_rate: LdpcRate::Rate3_4,
            cp_len: 96,
        }
    }

    /// Recommend optimal per-subband bit-loading, LDPC rate, and CP length from measured 8-subband
    /// SNRs (dB) and relative passband attenuation (dB below the strongest subband).
    pub fn from_subband_snrs(snr_db: &[f32; 8], atten_db: &[f32; 8]) -> Self {
        let mut bits = [0u8; 8];
        for i in 0..8 {
            // Shut off severely rolled-off subbands (>18 dB below reference passband).
            if atten_db[i] > 18.0 {
                bits[i] = 0;
                continue;
            }
            let s = snr_db[i];
            bits[i] = if s >= 35.5 {
                10 // 1024-QAM
            } else if s >= 29.0 {
                8 // 256-QAM
            } else if s >= 22.0 {
                6 // 64-QAM
            } else if s >= 15.0 {
                4 // 16-QAM
            } else if s >= 7.5 {
                2 // QPSK
            } else {
                0
            };
        }
        // Guarantee at least SB0 QPSK fallback if the entire probe was noisy.
        if bits.iter().all(|&b| b == 0) {
            bits[0] = 2;
        }

        let active_cnt = bits.iter().filter(|&&b| b > 0).count();
        let min_active_bits = bits.iter().copied().filter(|&b| b > 0).min().unwrap_or(2);
        let max_active_bits = bits.iter().copied().max().unwrap_or(2);

        let ldpc_rate = if active_cnt <= 2 {
            // Narrowband / PSTN path: maximize reliability with Rate 3/4.
            LdpcRate::Rate3_4
        } else if min_active_bits >= 8 {
            LdpcRate::Rate7_8
        } else if max_active_bits >= 6 && min_active_bits >= 6 {
            LdpcRate::Rate5_6
        } else {
            LdpcRate::Rate3_4
        };

        let cp_len = if active_cnt <= 2 {
            96 // Steep PSTN IIR group delay protection
        } else if bits[7] >= 8 && min_active_bits >= 8 {
            24 // Clean flat 48 kHz wired/virtual interface
        } else if min_active_bits >= 6 {
            32 // Clean 44.1 kHz / moderate wideband
        } else {
            64 // Acoustic / dispersive room protection
        };

        Self {
            subband_bits: bits,
            ldpc_rate,
            cp_len,
        }
    }

    /// Take the symmetric worst-case intersection of `A->B` and `B->A` profiles.
    pub fn intersect(self, other: Self) -> Self {
        let mut bits = [0u8; 8];
        for i in 0..8 {
            bits[i] = self.subband_bits[i].min(other.subband_bits[i]);
        }
        if bits.iter().all(|&b| b == 0) {
            bits[0] = 2;
        }
        Self {
            subband_bits: bits,
            ldpc_rate: self.ldpc_rate.min(other.ldpc_rate),
            cp_len: self.cp_len.max(other.cp_len),
        }
    }

    /// Raw bits carried per single 512-pt OFDM data symbol across all active non-pilot bins.
    pub fn raw_bits_per_symbol(&self) -> usize {
        let mut total = 0usize;
        for (sb_idx, &(lo, hi)) in VX2_SUBBANDS.iter().enumerate() {
            let b = self.subband_bits[sb_idx] as usize;
            if b == 0 {
                continue;
            }
            for bin in lo..=hi {
                if !VX2_PILOT_BINS.contains(&bin) {
                    total += b;
                }
            }
        }
        total
    }

#[allow(dead_code)]
    /// Number of active non-pilot data subcarriers.
    pub fn active_data_bins(&self) -> usize {
        let mut count = 0usize;
        for (sb_idx, &(lo, hi)) in VX2_SUBBANDS.iter().enumerate() {
            if self.subband_bits[sb_idx] == 0 {
                continue;
            }
            for bin in lo..=hi {
                if !VX2_PILOT_BINS.contains(&bin) {
                    count += 1;
                }
            }
        }
        count
    }

    /// Uncoded physical-layer throughput in bps (excluding STS/LTS preamble).
    pub fn raw_bitrate_bps(&self) -> u32 {
        let sym_samples = 512 + self.cp_len;
        let sym_rate = 48_000.0 / sym_samples as f64;
        (self.raw_bits_per_symbol() as f64 * sym_rate).round() as u32
    }

    /// Net coded throughput in bps after QC-LDPC redundancy.
    pub fn net_bitrate_bps(&self) -> u32 {
        (self.raw_bitrate_bps() as f32 * self.ldpc_rate.ratio()).round() as u32
    }

    /// Highest active bits/subcarrier (`2, 4, 6, 8, or 10`), used for Constellation rendering & labels.
    pub fn dominant_bits_per_sc(&self) -> u8 {
        self.subband_bits.iter().copied().max().unwrap_or(2).max(2)
    }

    pub fn dominant_qam_name(&self) -> &'static str {
        match self.dominant_bits_per_sc() {
            10 => "1024-QAM",
            8 => "256-QAM",
            6 => "64-QAM",
            4 => "16-QAM",
            _ => "QPSK",
        }
    }

    /// Active passband lower and upper frequencies in Hz for FFT visual markers.
    pub fn active_band_hz(&self) -> (f32, f32) {
        let df = 48_000.0 / 512.0;
        let mut lo_bin = 4usize;
        let mut hi_bin = 35usize;
        let mut found = false;
        for (i, &(lo, hi)) in VX2_SUBBANDS.iter().enumerate() {
            if self.subband_bits[i] > 0 {
                if !found {
                    lo_bin = lo;
                    found = true;
                }
                hi_bin = hi;
            }
        }
        (lo_bin as f32 * df, hi_bin as f32 * df)
    }

    /// Encode into a compact 16-byte ASCII token like `"AAAAAAAA:7:24"` for handshake negotiation.
    pub fn encode_compact(&self) -> String {
        let mut bl = String::with_capacity(8);
        for &b in &self.subband_bits {
            let ch = match b {
                10 => 'A',
                8 => '8',
                6 => '6',
                4 => '4',
                2 => '2',
                _ => '0',
            };
            bl.push(ch);
        }
        format!("{}:{}:{}", bl, self.ldpc_rate.code_char(), self.cp_len)
    }

    /// Decode a compact token produced by [`Self::encode_compact`].
    pub fn decode_compact(s: &str) -> Option<Self> {
        let mut parts = s.trim().split(':');
        let bl = parts.next()?;
        let rate_s = parts.next()?;
        let cp_s = parts.next()?;
        if bl.len() != 8 {
            return None;
        }
        let mut subband_bits = [0u8; 8];
        for (i, ch) in bl.chars().enumerate() {
            subband_bits[i] = match ch {
                'A' | 'a' => 10,
                '8' => 8,
                '6' => 6,
                '4' => 4,
                '2' => 2,
                '0' => 0,
                _ => return None,
            };
        }
        let ldpc_rate = LdpcRate::from_code_char(rate_s.chars().next()?)?;
        let cp_len: usize = cp_s.parse().ok()?;
        if !matches!(cp_len, 24 | 32 | 64 | 96) {
            return None;
        }
        Some(Self {
            subband_bits,
            ldpc_rate,
            cp_len,
        })
    }

    /// Human-readable status badge (e.g. `"VX2 169k 1024-QAM [7/8]"`).
    pub fn label(&self) -> String {
        let kbps = self.net_bitrate_bps() as f32 / 1000.0;
        format!(
            "VX2 {:.1}k {} [{}]",
            kbps,
            self.dominant_qam_name(),
            self.ldpc_rate.label()
        )
    }

    /// Pack this complete `Vx2Profile` into 4 compact bytes for the per-frame `V.X2` `SIG` header.
    pub fn pack_bytes(&self) -> [u8; 4] {
        let mut bits24: u32 = 0;
        for (i, &b) in self.subband_bits.iter().enumerate() {
            let code: u32 = match b {
                2 => 1,
                4 => 2,
                6 => 3,
                8 => 4,
                10 => 5,
                _ => 0,
            };
            bits24 |= (code & 0x7) << (i * 3);
        }
        let rate_code: u8 = match self.ldpc_rate {
            LdpcRate::Rate3_4 => 0,
            LdpcRate::Rate5_6 => 1,
            LdpcRate::Rate7_8 => 2,
        };
        let cp_code: u8 = match self.cp_len {
            24 => 0,
            32 => 1,
            64 => 2,
            _ => 3, // 96
        };
        [
            ((bits24 >> 16) & 0xFF) as u8,
            ((bits24 >> 8) & 0xFF) as u8,
            (bits24 & 0xFF) as u8,
            (rate_code << 6) | (cp_code << 4),
        ]
    }

    /// Unpack 4 bytes from a per-frame `V.X2` `SIG` header back into a validated [`Vx2Profile`].
    pub fn unpack_bytes(bytes: [u8; 4]) -> Option<Self> {
        let bits24 = ((bytes[0] as u32) << 16) | ((bytes[1] as u32) << 8) | (bytes[2] as u32);
        let mut subband_bits = [0u8; 8];
        for (i, slot) in subband_bits.iter_mut().enumerate() {
            let code = (bits24 >> (i * 3)) & 0x7;
            *slot = match code {
                0 => 0,
                1 => 2,
                2 => 4,
                3 => 6,
                4 => 8,
                5 => 10,
                _ => return None,
            };
        }
        if subband_bits.iter().all(|&b| b == 0) {
            return None;
        }
        let ldpc_rate = match (bytes[3] >> 6) & 0x3 {
            0 => LdpcRate::Rate3_4,
            1 => LdpcRate::Rate5_6,
            2 => LdpcRate::Rate7_8,
            _ => return None,
        };
        let cp_len = match (bytes[3] >> 4) & 0x3 {
            0 => 24,
            1 => 32,
            2 => 64,
            _ => 96,
        };
        Some(Self {
            subband_bits,
            ldpc_rate,
            cp_len,
        })
    }

    /// Step down one conservative modulation notch on active subbands (used by SRA on CRC burst).
    pub fn step_down_one_notch(&self) -> Self {
        let mut bits = self.subband_bits;
        let mut changed = false;
        let max_b = bits.iter().copied().max().unwrap_or(2);
        if max_b > 2 {
            for b in &mut bits {
                if *b == max_b {
                    *b -= 2;
                    changed = true;
                }
            }
        }
        let ldpc_rate = if !changed {
            match self.ldpc_rate {
                LdpcRate::Rate7_8 => LdpcRate::Rate5_6,
                _ => LdpcRate::Rate3_4,
            }
        } else if bits.iter().copied().max().unwrap_or(2) <= 4 {
            LdpcRate::Rate3_4
        } else {
            self.ldpc_rate
        };
        let cp_len = if self.cp_len < 64 { 64 } else { self.cp_len };
        Self {
            subband_bits: bits,
            ldpc_rate,
            cp_len,
        }
    }
}

/// Authentic historical PSTN dial-up standards plus the modern wideband `V.X1` & `V.X2` protocols.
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
    /// V.X1 HyperBand v1.0 (Modern 44.1 kHz PC Audio): up to 80,000 bps adaptive 32-Cross QAM (0.8-19.2 kHz).
    #[value(name = "vx1")]
    Vx1HyperBand,
    /// V.X2 HyperOFDM v2.0 (Shannon-pushing PC Audio): 512-pt DMT-OFDM + 1024-QAM + QC-LDPC (~169k net / 193k raw mono).
    #[value(name = "vx2")]
    Vx2HyperOfdm,
}

impl ModemPreset {
    pub const ALL: [ModemPreset; 10] = [
        ModemPreset::Bell103,
        ModemPreset::V21,
        ModemPreset::Bell202,
        ModemPreset::V22,
        ModemPreset::V22bis,
        ModemPreset::V32_4800,
        ModemPreset::V29_9600,
        ModemPreset::V32_9600,
        ModemPreset::Vx1HyperBand,
        ModemPreset::Vx2HyperOfdm,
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
            ModemPreset::Vx2HyperOfdm => "V.X2 HyperOFDM (170k 1024-QAM)",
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
            ModemPreset::Vx2HyperOfdm => Vx2Profile::turbo_48k_1024qam().net_bitrate_bps(),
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
            ModemPreset::Vx2HyperOfdm => 19_343,
        }
    }

    pub fn is_fsk(self) -> bool {
        matches!(
            self,
            ModemPreset::Bell103 | ModemPreset::V21 | ModemPreset::Bell202
        )
    }

    pub fn is_wideband(self) -> bool {
        matches!(self, ModemPreset::Vx1HyperBand | ModemPreset::Vx2HyperOfdm)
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
    /// Phone number dialed via ITU-T Q.23 DTMF (default `1145141919`, editable via `ATDT`).
    pub dial_number: String,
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
            dial_number: cli.dial_number,
            dtmf_duration_ms: 68,
            carrier_wait_secs: 15,
            v42_enabled: !cli.no_v42,
            v42bis_enabled: !cli.no_v42bis,
            sra_enabled: !cli.no_sra,
        }
    }
}
