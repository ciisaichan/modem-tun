//! Digital Signal Processing (DSP) subsystem: framing, CPFSK modulation/demodulation,
//! constellation projection, retro dial-up handshake synthesis, and FFT spectrum analysis.

pub mod framing;
pub mod fsk;
pub mod handshake;
pub mod spectrum;

/// Fixed internal audio processing sample rate (standard native CoreAudio / BlackHole rate).
pub const SAMPLE_RATE: u32 = 48_000;

/// 32-bit high-autocorrelation Start-of-Frame Delimiter (CCSDS-style sync word).
pub const SYNC_WORD: u32 = 0x1ACF_FC1D;

/// Maximum accepted frame payload size in bytes.
pub const MAX_FRAME_PAYLOAD: usize = 1600;
