//! Authentic single-carrier passband QAM & DPSK modem engine implementing:
//! - ITU-T V.22 (1200 bps, 600 Bd, 4-DPSK) & V.22bis (2400 bps, 16-QAM)
//! - ITU-T V.32 (4800/9600 bps) & V.29 (9600 bps 16-Star QAM)
//! - Modern `V.X1 HyperBand v1.0` (up to 80 kbps 32-Cross QAM with T/2-FFE + T-DFE MMSE)

mod demodulator;
mod equalizer;
mod modulator;
mod profile;

#[cfg(test)]
mod tests;

pub use self::demodulator::QamDemodulator;
pub use self::modulator::QamModulator;
pub use self::profile::QamProfile;

pub(super) const CLOCK_WAKE_SYMS: usize = 16;

/// 16-symbol high-autocorrelation complex sync sequence on the diagonal ring (`±0.7071 ± 0.7071j`).
/// Peak autocorrelation = 16.0; resolves exact frame boundary, 360° carrier phase, and AGC gain.
pub(super) const SYNC_SIGNS: [f32; 16] = [
    1.0, 1.0, 1.0, 1.0, -1.0, 1.0, -1.0, 1.0, 1.0, -1.0, -1.0, 1.0, -1.0, -1.0, -1.0, 1.0,
];

pub(super) const INV_SQRT2: f32 = std::f32::consts::FRAC_1_SQRT_2;
