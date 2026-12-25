//! Unified physical-layer modem interface abstracting narrowband FSK (Bell 103 / V.21 / Bell 202)
//! and single-carrier passband QAM/DPSK (V.22 / V.22bis / V.29 / V.32).

use crate::config::{ModemPreset, NodeRole, Vx1Tier, Vx2Profile};
use crate::dsp::fsk::{FskDemodulator, FskModulator, FskProfile};
use crate::dsp::ofdm::{ideal_qam_targets, OfdmDemodulator, OfdmModulator};
use crate::dsp::qam::{QamDemodulator, QamModulator, QamProfile};
use crate::telemetry::ConstellationPoint;

/// One demodulated data-link frame.
#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub flags: u8,
    pub payload: Vec<u8>,
    pub crc_ok: bool,
    pub airtime_ms: f32,
}

/// Real-time per-frame physical channel diagnostics emitted by wideband modems (e.g. V.X2 OFDM).
#[derive(Debug, Clone)]
pub struct ChannelDiagSample {
    /// Per-subband measured SNR in dB (`SB0..SB7`).
    pub subband_snr_db: [f32; 8],
    /// Per-subband attenuation in dB relative to strongest subband (`SB0..SB7`).
    pub subband_atten_db: [f32; 8],
    /// Per-bin SNR in dB across all 228 OFDM bins (`k = 4..=231`).
    pub bin_snr_db: Vec<f32>,
    /// Active `Vx2Profile` decoded from the frame's self-describing `SIG` header.
    pub rx_profile: Vx2Profile,
    /// True if the frame passed CRC-32 cleanly.
    pub crc_ok: bool,
}

/// Output emitted by [`ModemDemodulator::process_samples`].
#[derive(Debug)]
pub struct DemodOutput {
    pub frames: Vec<DecodedFrame>,
    pub constellation_points: Vec<ConstellationPoint>,
    pub carrier_detect: bool,
    pub new_sync_locks: u64,
    pub new_header_errors: u64,
    pub channel_diag: Option<ChannelDiagSample>,
}

impl DemodOutput {
    /// Helper for demodulators without per-subcarrier channel diagnostics.
    #[allow(dead_code)]
    pub fn empty(carrier_detect: bool) -> Self {
        Self {
            frames: Vec::new(),
            constellation_points: Vec::new(),
            carrier_detect,
            new_sync_locks: 0,
            new_header_errors: 0,
            channel_diag: None,
        }
    }
}

/// Visual & frequency metadata exposed to the Dear ImGui FFT and Constellation panels.
#[derive(Clone, Debug)]
pub struct ModemVisualSpec {
    /// Key reference frequencies in Hz (Mark/Space tones for FSK, or Carrier Hz for QAM/DPSK).
    pub marker_freqs_hz: Vec<f32>,
    /// Ideal constellation targets `[(x, y, optional_label)]` normalized inside the unit circle.
    pub constellation_targets: Vec<(f32, f32, &'static str)>,
    pub axis_x_label: &'static str,
    pub axis_y_label: &'static str,
}

/// Uniform modulator trait implemented by both FSK and QAM/DPSK engines.
pub trait ModemModulator: Send {
    fn modulate_frame(&mut self, flags: u8, payload: &[u8]) -> Vec<f32>;

    /// Dynamically switch `V.X2 HyperOFDM` modulation profile mid-call (SRA); no-op for other PHYs.
    fn set_vx2_profile(&mut self, _profile: Vx2Profile) {}
}

/// Uniform demodulator trait implemented by both FSK and QAM/DPSK engines.
pub trait ModemDemodulator: Send {
    fn process_samples(&mut self, samples: &[f32]) -> DemodOutput;
}

/// Build TX and RX modulator/demodulator instances for a given standard and endpoint role.
pub fn build_tx_rx_modems(
    preset: ModemPreset,
    role: NodeRole,
) -> (Box<dyn ModemModulator>, Box<dyn ModemDemodulator>) {
    build_tx_rx_modems_for_session(preset, role, None, None)
}

/// Build TX and RX modulator/demodulator instances, honoring an optional negotiated `V.X1` tier.
#[allow(dead_code)]
pub fn build_tx_rx_modems_for_tier(
    preset: ModemPreset,
    role: NodeRole,
    vx1_tier: Option<Vx1Tier>,
) -> (Box<dyn ModemModulator>, Box<dyn ModemDemodulator>) {
    build_tx_rx_modems_for_session(preset, role, vx1_tier, None)
}

/// Build TX and RX modulator/demodulator instances, honoring negotiated `V.X1` or `V.X2` parameters.
pub fn build_tx_rx_modems_for_session(
    preset: ModemPreset,
    role: NodeRole,
    vx1_tier: Option<Vx1Tier>,
    vx2_profile: Option<Vx2Profile>,
) -> (Box<dyn ModemModulator>, Box<dyn ModemDemodulator>) {
    let tx_high = matches!(role, NodeRole::Answerer);
    let rx_high = matches!(role, NodeRole::Caller);

    if preset.is_fsk() {
        let tx_prof = FskProfile::for_standard(preset, tx_high);
        let rx_prof = FskProfile::for_standard(preset, rx_high);
        (
            Box::new(FskModulator::new(tx_prof)),
            Box::new(FskDemodulator::new(rx_prof)),
        )
    } else if preset == ModemPreset::Vx2HyperOfdm {
        let prof = vx2_profile.unwrap_or_else(Vx2Profile::turbo_48k_1024qam);
        (
            Box::new(OfdmModulator::new(prof)),
            Box::new(OfdmDemodulator::new(prof)),
        )
    } else if preset == ModemPreset::Vx1HyperBand {
        let tier = vx1_tier.unwrap_or(Vx1Tier::T4Turbo80k);
        let tx_prof = QamProfile::for_vx1_tier(tier);
        let rx_prof = QamProfile::for_vx1_tier(tier);
        (
            Box::new(QamModulator::new(tx_prof)),
            Box::new(QamDemodulator::new(rx_prof)),
        )
    } else {
        let tx_prof = QamProfile::for_standard(preset, tx_high);
        let rx_prof = QamProfile::for_standard(preset, rx_high);
        (
            Box::new(QamModulator::new(tx_prof)),
            Box::new(QamDemodulator::new(rx_prof)),
        )
    }
}

/// Build the visual specification for rendering FFT markers and Constellation targets.
#[allow(dead_code)]
pub fn visual_spec(preset: ModemPreset, use_high_band: bool) -> ModemVisualSpec {
    visual_spec_for_session(preset, use_high_band, None, None)
}

/// Build the visual specification, honoring negotiated `V.X1` tier or `V.X2` OFDM profile.
pub fn visual_spec_for_session(
    preset: ModemPreset,
    use_high_band: bool,
    vx1_tier: Option<Vx1Tier>,
    vx2_profile: Option<Vx2Profile>,
) -> ModemVisualSpec {
    if preset.is_fsk() {
        let prof = FskProfile::for_standard(preset, use_high_band);
        ModemVisualSpec {
            marker_freqs_hz: vec![prof.space_hz, prof.mark_hz],
            constellation_targets: vec![(-0.75, 0.0, "0"), (0.75, 0.0, "1")],
            axis_x_label: "Freq Disc",
            axis_y_label: "Jitter",
        }
    } else if preset == ModemPreset::Vx2HyperOfdm {
        let prof = vx2_profile.unwrap_or_else(Vx2Profile::turbo_48k_1024qam);
        let (f_lo, f_hi) = prof.active_band_hz();
        ModemVisualSpec {
            marker_freqs_hz: vec![f_lo, f_hi],
            constellation_targets: ideal_qam_targets(prof.dominant_bits_per_sc()),
            axis_x_label: "I",
            axis_y_label: "Q",
        }
    } else {
        let prof = if preset == ModemPreset::Vx1HyperBand {
            QamProfile::for_vx1_tier(vx1_tier.unwrap_or(Vx1Tier::T4Turbo80k))
        } else {
            QamProfile::for_standard(preset, use_high_band)
        };
        ModemVisualSpec {
            marker_freqs_hz: vec![prof.carrier_hz],
            constellation_targets: prof.ideal_constellation_targets(),
            axis_x_label: "I",
            axis_y_label: "Q",
        }
    }
}
