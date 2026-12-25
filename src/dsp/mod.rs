//! Digital Signal Processing (DSP) subsystem: framing, ITU-T scramblers, RRC/PSTN filters,
//! narrowband FSK (Bell 103 / V.21 / Bell 202), passband QAM/DPSK (V.22 / V.22bis / V.29 / V.32),
//! retro dial-up handshake synthesis, and FFT spectrum analysis.

pub mod aec;
pub mod framing;
pub mod fsk;
pub mod handshake;
pub mod ldpc;
pub mod modem;
pub mod ofdm;
pub mod qam;
pub mod rrc;
pub mod scrambler;
pub mod spectrum;
pub mod v42;

/// Fixed internal audio processing sample rate (standard native CoreAudio / BlackHole rate).
pub const SAMPLE_RATE: u32 = 48_000;

/// 32-bit high-autocorrelation Start-of-Frame Delimiter (CCSDS-style sync word for FSK).
pub const SYNC_WORD: u32 = 0x1ACF_FC1D;

/// Maximum accepted frame payload size in bytes.
pub const MAX_FRAME_PAYLOAD: usize = 1600;
