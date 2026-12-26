//! `V.X2 HyperOFDM v2.0` DMT-OFDM burst modulator with self-describing `SIG` headers and hitless SRA.

use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use crate::config::Vx2Profile;
use crate::dsp::framing::FLAG_CTRL;
use crate::dsp::ldpc::encode_shortened_interleaved;
use crate::dsp::modem::ModemModulator;
use crate::dsp::scrambler::ScramblerKind;
use crate::dsp::MAX_FRAME_PAYLOAD;

use super::{
    apply_quad_rot, build_lts_base, build_sts_base, crc16_ccitt, ifft_real_symbol_into,
    is_wideband_profile, map_gray_qam, pilot_polarity, push_with_cp, symbol_phase_mask,
    ActiveLayout, LTS_CP, LTS_TOTAL_LEN, OFDM_FFT_LEN, SIG_BITS, SIG_BYTES, SIG_CP, SIG_MAGIC_SRA,
    STS_CP, STS_TOTAL_LEN,
};

/// `V.X2 HyperOFDM v2.0` DMT-OFDM burst modulator with per-frame self-describing `SIG` headers
/// and hitless mid-call Dynamic Seamless Rate Adaptation (SRA).
pub struct OfdmModulator {
    profile: Vx2Profile,
    layout: ActiveLayout,
    sig_profile: Vx2Profile,
    sig_layout: ActiveLayout,
    ifft: Arc<dyn Fft<f32>>,
    freq_buf: Vec<Complex<f32>>,
    ifft_work: Vec<Complex<f32>>,
    ifft_scratch: Vec<Complex<f32>>,
    sts_base: Vec<f32>,
    lts_base: Vec<f32>,
}

impl OfdmModulator {
    pub fn new(profile: Vx2Profile) -> Self {
        let wideband = is_wideband_profile(&profile);
        let sig_profile = Vx2Profile::robust_control(wideband);
        let sig_layout = ActiveLayout::from_profile(&sig_profile);
        let layout = ActiveLayout::from_profile(&profile);
        let lts_bins: Vec<usize> = if wideband {
            (4..=231).collect()
        } else {
            (4..=35).collect()
        };

        let mut planner = FftPlanner::<f32>::new();
        let ifft = planner.plan_fft_inverse(OFDM_FFT_LEN);
        let scratch_len = ifft.get_inplace_scratch_len();
        let sts_base = build_sts_base(&ifft, &sig_layout.all_bins);
        let lts_base = build_lts_base(&ifft, &lts_bins);
        Self {
            profile,
            layout,
            sig_profile,
            sig_layout,
            ifft,
            freq_buf: vec![Complex::new(0.0, 0.0); OFDM_FFT_LEN / 2],
            ifft_work: vec![Complex::new(0.0, 0.0); OFDM_FFT_LEN],
            ifft_scratch: vec![Complex::new(0.0, 0.0); scratch_len],
            sts_base,
            lts_base,
        }
    }
}

impl ModemModulator for OfdmModulator {
    fn set_vx2_profile(&mut self, profile: Vx2Profile) {
        self.profile = profile;
        self.layout = ActiveLayout::from_profile(&profile);
    }

    fn modulate_frame(&mut self, flags: u8, payload: &[u8]) -> Vec<f32> {
        let payload_len = payload.len().min(MAX_FRAME_PAYLOAD);

        // Control frames (e.g. SRA rate-change feedback) ALWAYS modulate with ultra-robust QPSK
        // + LDPC 3/4 so rate step-down commands survive even when data QAM SNR suddenly collapses!
        let (frame_profile, frame_layout) = if flags == FLAG_CTRL {
            (self.sig_profile, &self.sig_layout)
        } else {
            (self.profile, &self.layout)
        };

        // 1. Scramble payload (ITU V.29/V.32 23-bit LFSR) + append CRC-32.
        let mut inner = Vec::with_capacity(payload_len + 4);
        inner.extend_from_slice(&payload[..payload_len]);
        ScramblerKind::ItuV29V32.scramble_bytes(&mut inner);
        let crc = crc32fast::hash(&inner);
        inner.extend_from_slice(&crc.to_be_bytes());

        // 2. Encode with shortened, interleaved QC-LDPC.
        let coded_bits = encode_shortened_interleaved(frame_profile.ldpc_rate, &inner);

        // 3. Build self-describing 80-bit SIG header:
        //    `[0xD3, flags, len_hi, len_lo, prof[0..4], crc16_hi, crc16_lo]`.
        let mut sig_bytes = [0u8; SIG_BYTES];
        sig_bytes[0] = SIG_MAGIC_SRA;
        sig_bytes[1] = flags;
        sig_bytes[2] = ((payload_len >> 8) & 0xFF) as u8;
        sig_bytes[3] = (payload_len & 0xFF) as u8;
        let packed = frame_profile.pack_bytes();
        sig_bytes[4..8].copy_from_slice(&packed);
        let sig_crc = crc16_ccitt(&sig_bytes[..8]);
        sig_bytes[8] = (sig_crc >> 8) as u8;
        sig_bytes[9] = (sig_crc & 0xFF) as u8;

        let mut sig_bits = [0u8; SIG_BITS];
        for (i, &byte) in sig_bytes.iter().enumerate() {
            for b in 0..8 {
                sig_bits[i * 8 + b] = (byte >> (7 - b)) & 1;
            }
        }

        // 4. Assemble time-domain OFDM burst: Guard + STS + LTS + SIG(fixed CP=64) + DATA(dynamic CP) + Guard.
        let data_syms = coded_bits.len().div_ceil(frame_layout.bits_per_sym.max(1));
        let sig_len = OFDM_FFT_LEN + SIG_CP;
        let data_len = OFDM_FFT_LEN + frame_profile.cp_len;
        let total_est = 64
            + STS_TOTAL_LEN
            + LTS_TOTAL_LEN
            + self.sig_layout.sig_syms * sig_len
            + data_syms * data_len;
        let mut out = Vec::with_capacity(total_est);

        // Leading silence guard.
        out.extend(std::iter::repeat_n(0.0f32, 16));

        // STS (4×128 + 32 CP).
        let sts_start = out.len();
        push_with_cp(&mut out, &self.sts_base, STS_CP);
        let sts_end = out.len();

        // LTS (64 CP + 2×512 across all 228 bins on wideband, enabling continuous SRA probing!).
        out.extend_from_slice(&self.lts_base[OFDM_FFT_LEN - LTS_CP..OFDM_FFT_LEN]);
        out.extend_from_slice(&self.lts_base);
        out.extend_from_slice(&self.lts_base);

        // SIG OFDM symbol(s): robust QPSK repetition across `sig_layout` with fixed `SIG_CP = 64`.
        let mut time_buf = [0.0f32; OFDM_FFT_LEN];
        let mut sig_bit_cursor = 0usize;
        for s_idx in 0..self.sig_layout.sig_syms {
            self.freq_buf.fill(Complex::new(0.0, 0.0));
            for &p_bin in &self.sig_layout.pilot_bins {
                self.freq_buf[p_bin] = Complex::new(pilot_polarity(s_idx, p_bin), 0.0);
            }
            for &(bin, _) in &self.sig_layout.data_bins {
                let b0 = sig_bits[sig_bit_cursor % SIG_BITS];
                let b1 = sig_bits[(sig_bit_cursor + 1) % SIG_BITS];
                sig_bit_cursor += 2;
                let sym = map_gray_qam(&[b0, b1], 2);
                self.freq_buf[bin] = apply_quad_rot(sym, symbol_phase_mask(s_idx, bin));
            }
            ifft_real_symbol_into(
                &self.ifft,
                &self.freq_buf,
                self.sig_layout.all_bins.len(),
                &mut self.ifft_work,
                &mut self.ifft_scratch,
                &mut time_buf,
            );
            push_with_cp(&mut out, &time_buf, SIG_CP);
        }

        // DATA OFDM symbols: dynamic per-frame 8-subband bit-loaded Gray QAM + comb pilots.
        let mut bit_cursor = 0usize;
        for d_idx in 0..data_syms {
            let sym_num = self.sig_layout.sig_syms + d_idx;
            self.freq_buf.fill(Complex::new(0.0, 0.0));
            for &p_bin in &frame_layout.pilot_bins {
                self.freq_buf[p_bin] = Complex::new(pilot_polarity(sym_num, p_bin), 0.0);
            }
            for &(bin, b_sc) in &frame_layout.data_bins {
                let b_usize = b_sc as usize;
                let mut tmp = [0u8; 10];
                for j in 0..b_usize {
                    tmp[j] = if bit_cursor + j < coded_bits.len() {
                        coded_bits[bit_cursor + j]
                    } else {
                        ((symbol_phase_mask(sym_num + j, bin)) & 1) as u8
                    };
                }
                bit_cursor += b_usize;
                let sym = map_gray_qam(&tmp[..b_usize], b_sc);
                self.freq_buf[bin] = apply_quad_rot(sym, symbol_phase_mask(sym_num, bin));
            }
            ifft_real_symbol_into(
                &self.ifft,
                &self.freq_buf,
                frame_layout.all_bins.len(),
                &mut self.ifft_work,
                &mut self.ifft_scratch,
                &mut time_buf,
            );
            push_with_cp(&mut out, &time_buf, frame_profile.cp_len);
        }

        // Trailing silence guard.
        out.extend(std::iter::repeat_n(0.0f32, 32));

        // Match STS peak to the burst's maximum DATA peak so any front-end SoftAgc peak ceiling
        // settles cleanly during STS instead of stepping mid-symbol inside LTS or DATA.
        let sts_peak = out[sts_start..sts_end]
            .iter()
            .map(|s| s.abs())
            .fold(0.0f32, f32::max);
        let body_peak = out[sts_end..]
            .iter()
            .map(|s| s.abs())
            .fold(0.0f32, f32::max);
        if sts_peak > 1e-4 && body_peak > sts_peak {
            let boost = (body_peak / sts_peak).min(1.8);
            for s in &mut out[sts_start..sts_end] {
                *s *= boost;
            }
        }

        // Linear peak backoff (NEVER hard-clip -> 0.0 dB clipping IMD even on 1024-QAM!).
        let peak = out.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        if peak > 0.88 {
            let scale = 0.88 / peak;
            for s in &mut out {
                *s *= scale;
            }
        }
        out
    }
}
