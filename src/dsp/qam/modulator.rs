//! Passband RRC-shaped QAM / DPSK burst modulator.

use std::f64::consts::TAU;

use crate::config::ModemPreset;
use crate::dsp::framing::encode_frame;
use crate::dsp::modem::ModemModulator;
use crate::dsp::rrc::design_rrc;

use super::equalizer::build_eq_train_syms;
use super::profile::{
    cross32_point, dpsk4_point, square16_point, v22_dibit_to_delta_q, v29_point,
    v29_tribit_to_delta_p, QamProfile, QamScheme,
};
use super::{CLOCK_WAKE_SYMS, INV_SQRT2, SYNC_SIGNS};

/// Passband RRC-shaped QAM/DPSK burst modulator.
pub struct QamModulator {
    profile: QamProfile,
    rrc: Vec<f32>,
    train_syms: Vec<(f32, f32)>,
    pub(super) carrier_phase: f64,
}

impl QamModulator {
    pub fn new(profile: QamProfile) -> Self {
        let rrc = design_rrc(
            profile.samples_per_symbol,
            profile.rrc_alpha,
            profile.rrc_half_span,
        );
        let train_syms = build_eq_train_syms(&profile);
        Self {
            profile,
            rrc,
            train_syms,
            carrier_phase: 0.0,
        }
    }
}

impl ModemModulator for QamModulator {
    fn modulate_frame(&mut self, flags: u8, payload: &[u8]) -> Vec<f32> {
        let frame_bytes = encode_frame(flags, payload, self.profile.scrambler);
        let bps = self.profile.bits_per_symbol;
        let data_syms = (frame_bytes.len() * 8).div_ceil(bps);

        // Use at least `rrc_half_span + 2` zero guard symbols on both ends (and >= 12 for wideband
        // V.X1 so the +8-symbol FFE lookahead stays cleanly buffered on the final CRC symbols).
        let guard_syms = if self.profile.is_wideband_vx1() {
            (self.profile.rrc_half_span + 2).max(12)
        } else {
            self.profile.rrc_half_span + 2
        };

        let mut syms: Vec<(f32, f32)> = Vec::with_capacity(
            guard_syms * 2
                + CLOCK_WAKE_SYMS
                + SYNC_SIGNS.len()
                + self.train_syms.len()
                + data_syms,
        );

        // Leading zero guard symbols so RRC filter starts cleanly from 0.
        syms.extend(std::iter::repeat_n((0.0, 0.0), guard_syms));

        // 16 alternating diagonal clock wakeup symbols.
        for i in 0..CLOCK_WAKE_SYMS {
            let s = if i.is_multiple_of(2) { INV_SQRT2 } else { -INV_SQRT2 };
            syms.push((s, s));
        }

        // 16 known high-autocorrelation sync symbols (resolves timing, 360° carrier phase, and AGC).
        for &sgn in &SYNC_SIGNS {
            syms.push((sgn * INV_SQRT2, sgn * INV_SQRT2));
        }

        // Broadband pseudo-random QPSK training symbols (32 for legacy voiceband, 160 for V.X1).
        syms.extend_from_slice(&self.train_syms);

        // Encode arbitrary-width symbols (`bps = 2, 4, 5`) from the MSB-first frame bitstream.
        let mut state_phase: u8 = 0;
        let mask = ((1u32 << bps) - 1) as u8;
        let mut bit_buf: u32 = 0;
        let mut bit_cnt: usize = 0;
        let emit_sym = |val: u8, state_phase: &mut u8, syms: &mut Vec<(f32, f32)>| {
            let pt = match self.profile.scheme {
                QamScheme::Dpsk4 => {
                    *state_phase = (*state_phase + v22_dibit_to_delta_q(val)) & 0b11;
                    dpsk4_point(*state_phase)
                }
                QamScheme::Square16 => {
                    let q_bits = (val >> 2) & 0b11;
                    let sub_bits = val & 0b11;
                    *state_phase = (*state_phase + v22_dibit_to_delta_q(q_bits)) & 0b11;
                    square16_point(*state_phase, sub_bits)
                }
                QamScheme::V29Star16 => {
                    let q1_amp = (val >> 3) & 1;
                    let tribit = val & 0b111;
                    *state_phase = (*state_phase + v29_tribit_to_delta_p(tribit)) & 0b111;
                    v29_point(*state_phase, q1_amp)
                }
                QamScheme::Cross32 => {
                    let q_bits = (val >> 3) & 0b11;
                    let sub_bits = val & 0b111;
                    *state_phase = (*state_phase + v22_dibit_to_delta_q(q_bits)) & 0b11;
                    cross32_point(*state_phase, sub_bits)
                }
            };
            syms.push(pt);
        };

        for &byte in &frame_bytes {
            bit_buf = (bit_buf << 8) | byte as u32;
            bit_cnt += 8;
            while bit_cnt >= bps {
                bit_cnt -= bps;
                let val = ((bit_buf >> bit_cnt) as u8) & mask;
                emit_sym(val, &mut state_phase, &mut syms);
            }
        }
        if bit_cnt > 0 {
            let val = ((bit_buf << (bps - bit_cnt)) as u8) & mask;
            emit_sym(val, &mut state_phase, &mut syms);
        }

        // Trailing zero guard symbols so RRC filter tails decay cleanly to silence.
        syms.extend(std::iter::repeat_n((0.0, 0.0), guard_syms));

        let sps = self.profile.samples_per_symbol;
        let rrc_len = self.rrc.len();
        let half = rrc_len / 2;
        let out_len = syms.len() * sps;
        let mut bb_i = vec![0.0f32; out_len];
        let mut bb_q = vec![0.0f32; out_len];

        // Pulse-shape upsampled complex symbols directly with the unit-energy RRC filter.
        // Wideband V.X1 backs off slightly to match V.X2's linear analog headroom (preventing
        // ADC clipping on hot real-world headphone/recorder loops).
        let (base_gain, peak_cap) = if self.profile.preset == ModemPreset::Vx1HyperBand {
            (0.34f32, 0.72f32)
        } else {
            (0.46f32, 0.92f32)
        };
        let tx_gain = base_gain * (sps as f32).sqrt();
        for (sym_idx, &(si, sq)) in syms.iter().enumerate() {
            if si == 0.0 && sq == 0.0 {
                continue;
            }
            let center = sym_idx * sps;
            let si_g = si * tx_gain;
            let sq_g = sq * tx_gain;
            for (k, &h) in self.rrc.iter().enumerate() {
                let dst = center as isize + k as isize - half as isize;
                if dst >= 0 && (dst as usize) < out_len {
                    bb_i[dst as usize] += si_g * h;
                    bb_q[dst as usize] += sq_g * h;
                }
            }
        }

        // Quadrature upconvert to passband carrier frequency `fc`.
        let sr = self.profile.sample_rate as f64;
        let dphi = TAU * (self.profile.carrier_hz as f64) / sr;
        let mut out = Vec::with_capacity(out_len);
        let mut peak = 0.0f32;
        for n in 0..out_len {
            let c = self.carrier_phase.cos() as f32;
            let s = self.carrier_phase.sin() as f32;
            let v = bb_i[n] * c - bb_q[n] * s;
            peak = peak.max(v.abs());
            out.push(v);
            self.carrier_phase += dphi;
            if self.carrier_phase >= TAU {
                self.carrier_phase -= TAU;
            }
        }
        // Linearly back off gain if a high-PAPR QAM sequence ever exceeds `peak_cap` (never hard-clip!).
        if peak > peak_cap {
            let scale = peak_cap / peak;
            for s in &mut out {
                *s *= scale;
            }
        }
        out
    }
}
