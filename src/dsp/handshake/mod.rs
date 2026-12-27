//! Authentic two-way over-audio ITU-T, Bell, `V.X1-HS`, and `V.X2-HS` handshake protocol engine.

mod answerer;
mod caller;
mod detectors;
mod io;
mod signals;

#[cfg(test)]
mod tests;

use crate::config::{HandshakeStyle, ModemPreset, Vx1Tier, Vx2Profile};

pub use self::answerer::run_answerer_handshake;
#[allow(unused_imports)]
pub use self::caller::{run_caller_handshake, run_caller_handshake_with_dial_opts};
#[allow(unused_imports)]
pub use self::signals::{
    gen_dial_sequence, gen_dial_tone, gen_dial_tone_for_region, gen_dtmf_string,
    gen_dtmf_string_with_modifiers, gen_pulse_dial_string, gen_ringback_for_region, DialOptions,
};
#[cfg(test)]
pub use self::detectors::{
    analyze_v34_comb_block, analyze_vx1_comb_samples, block_matches_dtmf,
    block_matches_dual_tone, block_matches_single_tone,
};
#[cfg(test)]
pub use self::signals::{
    gen_ansam, gen_dial_tone_and_dtmf, gen_v34_l1_l2_comb, gen_vx1_wideband_comb,
};

/// Default phone number dialed during the modem handshake sequence.
pub const DIAL_NUMBER: &str = "1145141919";

/// Exact ITU-T V.34 L1/L2 comb tone multipliers (`k * 150 Hz` from 150 Hz to 3750 Hz,
/// omitting `k = 6, 8, 12, 16` i.e. `900, 1200, 1800, 2400 Hz`).
pub(super) const V34_ACTIVE_HARMONICS: [usize; 21] = [
    1, 2, 3, 4, 5, 7, 9, 10, 11, 13, 14, 15, 17, 18, 19, 20, 21, 22, 23, 24, 25,
];
pub(super) const V34_NOTCH_HARMONICS: [usize; 4] = [6, 8, 12, 16];

/// `V.X1 HyperBand v1.0` wideband comb probe harmonics (`k * 500 Hz` across `0.5..19.5 kHz`):
/// 31 active tones + 8 silent notches split across 4 subbands (exact integer bins in 960-sample DFT).
pub(super) const VX1_LOW_ACTIVE: [usize; 6] = [1, 2, 3, 5, 6, 7]; // 0.5..3.5 kHz
pub(super) const VX1_LOW_NOTCH: [usize; 1] = [4]; // 2.0 kHz
pub(super) const VX1_MID_ACTIVE: [usize; 11] = [9, 10, 11, 13, 14, 15, 17, 18, 19, 20, 21]; // 4.5..10.5 kHz
pub(super) const VX1_MID_NOTCH: [usize; 4] = [8, 12, 16, 22]; // 4, 6, 8, 11 kHz
pub(super) const VX1_UPPER_ACTIVE: [usize; 10] = [23, 24, 25, 26, 27, 29, 30, 31, 32, 33]; // 11.5..16.5 kHz
pub(super) const VX1_UPPER_NOTCH: [usize; 1] = [28]; // 14.0 kHz
pub(super) const VX1_ULTRA_ACTIVE: [usize; 4] = [35, 36, 37, 39]; // 17.5..19.5 kHz
pub(super) const VX1_ULTRA_NOTCH: [usize; 2] = [34, 38]; // 17.0, 19.0 kHz

pub(super) const VX1_ALL_ACTIVE_COUNT: usize = 31;

/// Resolved handshake variant determined by `(HandshakeStyle, ModemPreset)`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum HandshakeMode {
    /// Bell 103 / V.21 / Bell 202 era carrier answer + live FSK ACK.
    LegacyFsk,
    /// ITU-T V.22 / V.22bis: 2100 Hz ANS -> USB1 (2400+1800 Hz) -> S1 (1200 Hz) -> SB1.
    V22bis,
    /// ITU-T V.32: 2100 Hz ANS -> AA (1800 Hz) -> AC (600+3000 Hz) -> R1/R2 -> TRN/B1.
    V32,
    /// Iconic ITU-T V.8 + V.34: ANSam -> V.21 CM/JM -> Tone A/B + L1/L2 21-tone comb -> TRN.
    ClassicV8V34,
    /// Original `V.X1-HS v1.0`: X-WAKE -> X-ANS -> X-CHIRP (0.3-20 kHz) -> 31-tone comb -> QPSK X-NEG -> X-TRN.
    Vx1HyperBand,
    /// Original `V.X2-HS v2.0`: X2-WAKE -> X2-ANS -> 0.3-21k chirp + 8-sym 228-tone OFDM Sounder -> QPSK-OFDM X2-NEG -> X2-TRN.
    Vx2HyperOfdm,
}

pub(super) fn resolve_handshake_mode(style: HandshakeStyle, preset: ModemPreset) -> HandshakeMode {
    match style {
        HandshakeStyle::ClassicV8V34 => HandshakeMode::ClassicV8V34,
        HandshakeStyle::Auto | HandshakeStyle::Off => match preset {
            ModemPreset::Bell103 | ModemPreset::V21 | ModemPreset::Bell202 => {
                HandshakeMode::LegacyFsk
            }
            ModemPreset::V22 | ModemPreset::V22bis => HandshakeMode::V22bis,
            ModemPreset::V32_4800 | ModemPreset::V32_9600 => HandshakeMode::V32,
            ModemPreset::V29_9600 => HandshakeMode::ClassicV8V34,
            ModemPreset::Vx1HyperBand => HandshakeMode::Vx1HyperBand,
            ModemPreset::Vx2HyperOfdm => HandshakeMode::Vx2HyperOfdm,
        },
    }
}

/// Multi-subband line quality report produced by the `V.X1-HS v1.0` 31-tone wideband comb probe.
#[derive(Clone, Debug)]
pub struct Vx1LineProbeResult {
    pub snr_low_db: f32,
    pub snr_mid_db: f32,
    pub snr_upper_db: f32,
    pub snr_ultra_db: f32,
    pub overall_snr_db: f32,
    /// Highest usable frequency in Hz before rolloff (> 16 dB drop vs low band) or noise floor.
    pub fmax_hz: f32,
}

impl Vx1LineProbeResult {
    /// Recommend the highest sustainable `V.X1 HyperBand` tier calibrated to uncoded QAM BER margins.
    pub fn recommended_tier(&self) -> Vx1Tier {
        if self.fmax_hz >= 19_000.0 && self.snr_ultra_db >= 22.0 && self.overall_snr_db >= 25.0 {
            Vx1Tier::T4Turbo80k
        } else if self.fmax_hz >= 16_000.0
            && self.snr_upper_db >= 19.5
            && self.overall_snr_db >= 21.5
        {
            Vx1Tier::T3HiFi60k
        } else if self.fmax_hz >= 10_500.0 && self.snr_mid_db >= 17.5 {
            Vx1Tier::T2Wide32k
        } else if self.fmax_hz >= 10_500.0 && self.snr_mid_db >= 8.0 {
            Vx1Tier::T1Robust16k
        } else {
            Vx1Tier::VbPstn4800
        }
    }
}

/// Outcome returned when a live two-way handshake succeeds.
#[derive(Clone, Debug, Default)]
pub struct HandshakeOutcome {
    #[allow(dead_code)]
    pub measured_snr_db: Option<f32>,
    #[allow(dead_code)]
    pub measured_fmax_hz: Option<f32>,
    pub negotiated_vx1_tier: Option<Vx1Tier>,
    pub negotiated_vx2_profile: Option<Vx2Profile>,
}
