//! Authentic historical PSTN & modern wideband modem preset definitions.

use clap::ValueEnum;

use super::Vx2Profile;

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
