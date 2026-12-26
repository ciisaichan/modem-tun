//! Coherent passband QAM / DPSK demodulator with sync correlation, fractional timing recovery,
//! decision-directed Costas PLL, and FSE + DFE equalization.

use std::f64::consts::TAU;

use crate::dsp::framing::{decode_body, parse_header, FrameHeader, CRC32_LEN, HEADER_LEN};
use crate::dsp::modem::{DecodedFrame, DemodOutput, ModemDemodulator};
use crate::dsp::rrc::design_rrc;
use crate::telemetry::ConstellationPoint;

use super::equalizer::{
    build_eq_train_syms, build_sinc8_lut, solve_hermitian_cholesky, QamEqualizer,
    LEGACY_EQ_HALF, LEGACY_EQ_TAPS, VX1_FFE_POST, VX1_FFE_PRE, VX1_FFE_TAPS,
};
use super::profile::{
    cross32_point, dpsk4_point, square16_point, v22_delta_q_to_dibit, v29_delta_p_to_tribit,
    v29_point, QamProfile, QamScheme,
};
use super::{CLOCK_WAKE_SYMS, INV_SQRT2, SYNC_SIGNS};

enum QamRxState {
    Searching {
        /// `(best_sample_idx, best_corr_score, phase_rad, gain)`
        pending_lock: Option<(usize, f32, f64, f32)>,
    },
    ReceivingHeader {
        sample_pos: f64,
        sps_est: f64,
        phase_hat: f64,
        freq_hat: f64,
        gain_hat: f32,
        eq: QamEqualizer,
        prev_phase_state: u8,
        prev_y: (f32, f32),
        prev_c: (f32, f32),
        bits: Vec<u8>,
    },
    ReceivingPayload {
        header: FrameHeader,
        total_bytes: usize,
        sample_pos: f64,
        sps_est: f64,
        phase_hat: f64,
        freq_hat: f64,
        gain_hat: f32,
        eq: QamEqualizer,
        prev_phase_state: u8,
        prev_y: (f32, f32),
        prev_c: (f32, f32),
        bits: Vec<u8>,
    },
}

/// Coherent/differential passband QAM & DPSK demodulator with RRC matched filter,
/// adaptive FFE/DFE equalizer, 2nd-order Costas PLL, and Mueller-Müller timing recovery.
pub struct QamDemodulator {
    profile: QamProfile,
    /// Unit-phasor complex local oscillator (`cos(phase), sin(phase)`) — avoids per-sample trig.
    lo_re: f64,
    lo_im: f64,
    lo_step_re: f64,
    lo_step_im: f64,
    lo_renorm_cnt: u32,
    /// Time-reversed RRC taps for contiguous SIMD-vectorized dot products.
    rrc_rev: Vec<f32>,
    train_syms: Vec<(f32, f32)>,
    sinc_lut: [[f32; 8]; 65],
    /// Mirrored double-length complex delay lines (`2 * taps`) eliminating circular wrap branches.
    hist_re: Vec<f32>,
    hist_im: Vec<f32>,
    hist_pos: usize,
    /// Remaining non-zero FIR flush samples (`0` means delay line is identically zero).
    active_tail: usize,
    /// RRC-matched complex baseband buffer.
    bb_re: Vec<f32>,
    bb_im: Vec<f32>,
    read_pos: usize,
    search_step: usize,
    state: QamRxState,
    carrier_detect: bool,
    squelch_power: f32,
}

impl QamDemodulator {
    pub fn new(profile: QamProfile) -> Self {
        let mut rrc_rev = design_rrc(
            profile.samples_per_symbol,
            profile.rrc_alpha,
            profile.rrc_half_span,
        );
        rrc_rev.reverse();
        let train_syms = build_eq_train_syms(&profile);
        let sinc_lut = build_sinc8_lut();
        let taps = rrc_rev.len();
        let search_step = if profile.samples_per_symbol >= 60 { 2 } else { 1 };
        let sr = profile.sample_rate as f64;
        let lo_dphi = TAU * (profile.carrier_hz as f64) / sr;

        Self {
            profile,
            lo_re: 1.0,
            lo_im: 0.0,
            lo_step_re: lo_dphi.cos(),
            lo_step_im: lo_dphi.sin(),
            lo_renorm_cnt: 0,
            rrc_rev,
            train_syms,
            sinc_lut,
            hist_re: vec![0.0; taps * 2],
            hist_im: vec![0.0; taps * 2],
            hist_pos: 0,
            active_tail: 0,
            bb_re: Vec::with_capacity(16_384),
            bb_im: Vec::with_capacity(16_384),
            read_pos: 0,
            search_step,
            state: QamRxState::Searching { pending_lock: None },
            carrier_detect: false,
            squelch_power: 0.00025,
        }
    }

    /// Downconvert incoming audio by `-fc` and run the RRC matched filter.
    fn push_and_match_filter(&mut self, samples: &[f32]) {
        if self.active_tail == 0 && samples.iter().all(|&x| x.abs() <= 1e-12) {
            self.bb_re.resize(self.bb_re.len() + samples.len(), 0.0);
            self.bb_im.resize(self.bb_im.len() + samples.len(), 0.0);
            return;
        }

        let taps = self.rrc_rev.len();
        self.bb_re.reserve(samples.len());
        self.bb_im.reserve(samples.len());

        let mut lo_re = self.lo_re;
        let mut lo_im = self.lo_im;
        let step_re = self.lo_step_re;
        let step_im = self.lo_step_im;
        let mut renorm_cnt = self.lo_renorm_cnt;

        for &x in samples {
            if x.abs() <= 1e-12 {
                if self.active_tail == 0 {
                    self.bb_re.push(0.0);
                    self.bb_im.push(0.0);
                    continue;
                }
                self.active_tail -= 1;
                let pos = self.hist_pos;
                self.hist_re[pos] = 0.0;
                self.hist_re[pos + taps] = 0.0;
                self.hist_im[pos] = 0.0;
                self.hist_im[pos + taps] = 0.0;
            } else {
                self.active_tail = taps;
                let c = lo_re as f32;
                let s = lo_im as f32;
                let pos = self.hist_pos;
                let xr = 2.0 * x * c;
                let xi = -2.0 * x * s;
                self.hist_re[pos] = xr;
                self.hist_re[pos + taps] = xr;
                self.hist_im[pos] = xi;
                self.hist_im[pos + taps] = xi;
            }

            let nr = lo_re * step_re - lo_im * step_im;
            let ni = lo_re * step_im + lo_im * step_re;
            lo_re = nr;
            lo_im = ni;
            renorm_cnt = (renorm_cnt + 1) & 1023;
            if renorm_cnt == 0 {
                let inv = 1.5 - 0.5 * (lo_re * lo_re + lo_im * lo_im);
                lo_re *= inv;
                lo_im *= inv;
            }

            let start = self.hist_pos + 1;
            let (z_re, z_im) = dot_complex_real_fir(
                &self.hist_re[start..start + taps],
                &self.hist_im[start..start + taps],
                &self.rrc_rev,
            );

            self.hist_pos += 1;
            if self.hist_pos >= taps {
                self.hist_pos = 0;
            }

            self.bb_re.push(z_re);
            self.bb_im.push(z_im);
        }

        self.lo_re = lo_re;
        self.lo_im = lo_im;
        self.lo_renorm_cnt = renorm_cnt;
    }

    /// 8-tap 64-phase Hamming-windowed sinc interpolation of complex baseband at fractional `pos`.
    ///
    /// Maintains `< 0.03%` flatness across the full `±9.2 kHz` baseband of `V.X1` (`sps = 3`),
    /// eliminating fractional-phase droop in the `T/2`-spaced FFE.
    #[inline]
    fn sample_bb(&self, pos: f64) -> (f32, f32) {
        let last = self.bb_re.len() - 1;
        let idx = pos.floor().max(0.0) as usize;
        let t = (pos - idx as f64).clamp(0.0, 1.0);
        let pf = t * 64.0;
        let p0 = (pf.floor() as usize).min(63);
        let frac = (pf - p0 as f64) as f32;
        let w0 = &self.sinc_lut[p0];
        let w1 = &self.sinc_lut[p0 + 1];

        let mut re = 0.0f32;
        let mut im = 0.0f32;
        if idx >= 3 && idx + 4 <= last {
            let base = idx - 3;
            for k in 0..8 {
                let w = w0[k] + (w1[k] - w0[k]) * frac;
                re += self.bb_re[base + k] * w;
                im += self.bb_im[base + k] * w;
            }
        } else {
            for k in 0..8 {
                let w = w0[k] + (w1[k] - w0[k]) * frac;
                let si = (idx as isize + k as isize - 3).clamp(0, last as isize) as usize;
                re += self.bb_re[si] * w;
                im += self.bb_im[si] * w;
            }
        }
        (re, im)
    }

    /// Evaluate normalized complex cross-correlation of the 16 sync symbols at fractional `end_pos`.
    #[inline]
    fn sync_correlate_frac(&self, end_pos: f64) -> (f32, f64, f32, f32) {
        let sps = self.profile.samples_per_symbol as f64;
        let mut c_re = 0.0f64;
        let mut c_im = 0.0f64;
        let mut sig_energy = 0.0f64;

        for (k, &sgn) in SYNC_SIGNS.iter().enumerate() {
            let pos = end_pos - (SYNC_SIGNS.len() - 1 - k) as f64 * sps;
            let (zrf, zif) = self.sample_bb(pos);
            let zr = zrf as f64;
            let zi = zif as f64;
            sig_energy += zr * zr + zi * zi;

            let sr = (sgn * INV_SQRT2) as f64;
            let si = sr;
            c_re += zr * sr + zi * si;
            c_im += zi * sr - zr * si;
        }

        let corr_mag = c_re.hypot(c_im);
        let ref_energy = SYNC_SIGNS.len() as f64;
        let denom = (sig_energy * ref_energy).sqrt().max(1e-12);
        let norm_corr = (corr_mag / denom) as f32;
        let phase_rad = c_im.atan2(c_re);
        let gain = (corr_mag / ref_energy) as f32;
        let avg_power = (sig_energy / ref_energy) as f32;
        (norm_corr, phase_rad, gain, avg_power)
    }

    /// Evaluate normalized complex cross-correlation of the 16 sync symbols ending at `end_idx`.
    ///
    /// Returns `(norm_corr, carrier_phase_rad, agc_gain, avg_power)`.
    #[inline]
    fn sync_correlate(&self, end_idx: usize) -> (f32, f64, f32, f32) {
        let sps = self.profile.samples_per_symbol;
        let mut c_re = 0.0f64;
        let mut c_im = 0.0f64;
        let mut sig_energy = 0.0f64;

        // `SYNC_SIGNS[k]` has complex value `sgn * (1 + j) / sqrt(2)`, so `conj(s_k) = sgn * (1 - j) / sqrt(2)`.
        for (k, &sgn) in SYNC_SIGNS.iter().enumerate() {
            let idx = end_idx - (SYNC_SIGNS.len() - 1 - k) * sps;
            let zr = self.bb_re[idx] as f64;
            let zi = self.bb_im[idx] as f64;
            sig_energy += zr * zr + zi * zi;

            let sr = (sgn * INV_SQRT2) as f64;
            let si = sr;
            // z * conj(s) = (zr*sr + zi*si) + j*(zi*sr - zr*si)
            c_re += zr * sr + zi * si;
            c_im += zi * sr - zr * si;
        }

        let corr_mag = c_re.hypot(c_im);
        let ref_energy = SYNC_SIGNS.len() as f64; // Each sync symbol has unit magnitude `|s_k|^2 = 1`.
        let denom = (sig_energy * ref_energy).sqrt().max(1e-12);
        let norm_corr = (corr_mag / denom) as f32;
        let phase_rad = c_im.atan2(c_re);
        let gain = (corr_mag / ref_energy) as f32;
        let avg_power = (sig_energy / ref_energy) as f32;
        (norm_corr, phase_rad, gain, avg_power)
    }

    /// Nearest-neighbor decision + differential bit decode + real I/Q constellation point.
    #[inline]
    fn decide_symbol(
        &self,
        yi: f32,
        yq: f32,
        prev_phase_state: u8,
    ) -> (u8, u8, (f32, f32), ConstellationPoint) {
        const UI_SCALE: f32 = 0.86;
        match self.profile.scheme {
            QamScheme::Dpsk4 => {
                let q = quadrant_of(yi, yq);
                let (ci, cq) = dpsk4_point(q);
                let dq = (q + 4 - prev_phase_state) & 0b11;
                let dibit = v22_delta_q_to_dibit(dq);
                let evm = (yi - ci).hypot(yq - cq);
                let pt = ConstellationPoint {
                    x: (yi * UI_SCALE).clamp(-1.12, 1.12),
                    y: (yq * UI_SCALE).clamp(-1.12, 1.12),
                    symbol: q,
                    evm,
                };
                (dibit, q, (ci, cq), pt)
            }
            QamScheme::Square16 => {
                let q = quadrant_of(yi, yq);
                let mut best_sub = 0u8;
                let mut best_dist = f32::MAX;
                let mut best_c = (0.0f32, 0.0f32);
                for sub in 0..4u8 {
                    let (ci, cq) = square16_point(q, sub);
                    let d = (yi - ci) * (yi - ci) + (yq - cq) * (yq - cq);
                    if d < best_dist {
                        best_dist = d;
                        best_sub = sub;
                        best_c = (ci, cq);
                    }
                }
                let dq = (q + 4 - prev_phase_state) & 0b11;
                let q_bits = v22_delta_q_to_dibit(dq);
                let quadbit = (q_bits << 2) | best_sub;
                // Normalize EVM against average symbol spacing (`2 / sqrt(18) = 0.4714`).
                let evm = best_dist.sqrt() / 0.4714;
                let pt = ConstellationPoint {
                    x: (yi * UI_SCALE).clamp(-1.12, 1.12),
                    y: (yq * UI_SCALE).clamp(-1.12, 1.12),
                    symbol: q,
                    evm,
                };
                (quadbit, q, best_c, pt)
            }
            QamScheme::V29Star16 => {
                let mut best_p = 0u8;
                let mut best_amp = 0u8;
                let mut best_dist = f32::MAX;
                let mut best_c = (0.0f32, 0.0f32);
                for p in 0..8u8 {
                    for amp_bit in 0..2u8 {
                        let (ci, cq) = v29_point(p, amp_bit);
                        let d = (yi - ci) * (yi - ci) + (yq - cq) * (yq - cq);
                        if d < best_dist {
                            best_dist = d;
                            best_p = p;
                            best_amp = amp_bit;
                            best_c = (ci, cq);
                        }
                    }
                }
                let dp = (best_p + 8 - prev_phase_state) & 0b111;
                let tribit = v29_delta_p_to_tribit(dp);
                let quadbit = (best_amp << 3) | tribit;
                // Normalize EVM against V.29 minimum constellation spacing (`2 / 5 = 0.40`).
                let evm = best_dist.sqrt() / 0.40;
                let pt = ConstellationPoint {
                    x: (yi * UI_SCALE).clamp(-1.12, 1.12),
                    y: (yq * UI_SCALE).clamp(-1.12, 1.12),
                    symbol: best_p / 2,
                    evm,
                };
                (quadbit, best_p, best_c, pt)
            }
            QamScheme::Cross32 => {
                let q = quadrant_of(yi, yq);
                let mut best_sub = 0u8;
                let mut best_dist = f32::MAX;
                let mut best_c = (0.0f32, 0.0f32);
                for sub in 0..8u8 {
                    let (ci, cq) = cross32_point(q, sub);
                    let d = (yi - ci) * (yi - ci) + (yq - cq) * (yq - cq);
                    if d < best_dist {
                        best_dist = d;
                        best_sub = sub;
                        best_c = (ci, cq);
                    }
                }
                let dq = (q + 4 - prev_phase_state) & 0b11;
                let q_bits = v22_delta_q_to_dibit(dq);
                let sym5 = (q_bits << 3) | best_sub;
                // Normalize EVM against 32-Cross QAM minimum spacing (`2 / sqrt(34) = 0.3430`).
                let evm = best_dist.sqrt() / 0.3430;
                let pt = ConstellationPoint {
                    x: (yi * UI_SCALE).clamp(-1.12, 1.12),
                    y: (yq * UI_SCALE).clamp(-1.12, 1.12),
                    symbol: q,
                    evm,
                };
                (sym5, q, best_c, pt)
            }
        }
    }

    /// Estimate initial carrier frequency offset (`rad/symbol`) across all known preamble symbols
    /// (`16 sync + train_syms`: 48 legacy, 176 V.X1) so the Costas PLL starts frequency-locked.
    fn estimate_initial_freq_offset(&self, sync_end_pos: f64) -> f64 {
        let sps = self.profile.samples_per_symbol as f64;
        let sync_len = SYNC_SIGNS.len() as isize;
        let mut train_targets: Vec<(f32, f32)> =
            Vec::with_capacity(SYNC_SIGNS.len() + self.train_syms.len());
        for &sgn in &SYNC_SIGNS {
            train_targets.push((sgn * INV_SQRT2, sgn * INV_SQRT2));
        }
        train_targets.extend_from_slice(&self.train_syms);

        let half = train_targets.len() / 2;
        let mut c1_re = 0.0f64;
        let mut c1_im = 0.0f64;
        let mut c2_re = 0.0f64;
        let mut c2_im = 0.0f64;

        for (k, &(di, dq)) in train_targets.iter().enumerate() {
            let offset_syms = k as isize - (sync_len - 1);
            let pos = sync_end_pos + (offset_syms as f64) * sps;
            if pos < 4.0 || (pos.ceil() as usize) + 5 >= self.bb_re.len() {
                continue;
            }
            let (zr, zi) = self.sample_bb(pos);
            let pr = zr as f64 * di as f64 + zi as f64 * dq as f64;
            let pi = zi as f64 * di as f64 - zr as f64 * dq as f64;
            if k < half {
                c1_re += pr;
                c1_im += pi;
            } else {
                c2_re += pr;
                c2_im += pi;
            }
        }
        let ph1 = c1_im.atan2(c1_re);
        let ph2 = c2_im.atan2(c2_re);
        let mut dph = ph2 - ph1;
        while dph > std::f64::consts::PI {
            dph -= TAU;
        }
        while dph < -std::f64::consts::PI {
            dph += TAU;
        }
        (dph / half as f64).clamp(-0.04, 0.04)
    }

    /// Train the channel equalizer over the known preamble (`SYNC_SIGNS + train_syms`):
    /// - For wideband `V.X1`: exact Complex Cholesky MMSE joint 25-tap `T/2`-FFE + 24-tap `T`-DFE
    ///   trained on the 144 clean interior equations, followed by unbiased MMSE gain de-biasing
    ///   and post-equalization residual carrier frequency/phase refinement.
    /// - For legacy ITU-T voiceband presets: proven 9-tap `T`-spaced complex NLMS equalizer.
    ///
    /// Returns `(equalizer, header_phase_corr_rad, freq_corr_rad_per_sym)`.
    fn train_equalizer(
        &self,
        sync_end_pos: f64,
        phase_hat: f64,
        freq_hat: f64,
        gain_hat: f32,
    ) -> (QamEqualizer, f64, f64) {
        let wideband = self.profile.is_wideband_vx1();
        let mut eq = QamEqualizer::identity(wideband);
        let sps = self.profile.samples_per_symbol as f64;
        let inv_g = 1.0 / gain_hat.max(1e-5);
        let sync_len = SYNC_SIGNS.len() as isize;

        let mut train_targets: Vec<(f32, f32)> =
            Vec::with_capacity(SYNC_SIGNS.len() + self.train_syms.len());
        for &sgn in &SYNC_SIGNS {
            train_targets.push((sgn * INV_SQRT2, sgn * INV_SQRT2));
        }
        train_targets.extend_from_slice(&self.train_syms);

        if wideband {
            let n_ffe = eq.ffe_taps;
            let n_dfe = eq.dfe_taps;
            let l_tot = n_ffe + n_dfe;
            let post_syms = eq.post_span_syms();
            let pre_syms = eq.pre_span_syms();

            // Clean interior training indices `k` where all 24 past DFE symbols (`k-24..k-1`)
            // and all 25 FFE taps (`k-4.0..k+8.0`) lie strictly inside known training symbols.
            let k_start = n_dfe.max(pre_syms);
            let k_end = train_targets.len().saturating_sub(post_syms);

            let mut r_re = vec![0.0f64; l_tot * l_tot];
            let mut r_im = vec![0.0f64; l_tot * l_tot];
            let mut p_re = vec![0.0f64; l_tot];
            let mut p_im = vec![0.0f64; l_tot];
            let mut u_re = vec![0.0f64; l_tot];
            let mut u_im = vec![0.0f64; l_tot];
            let mut n_eq = 0usize;

            for k in k_start..k_end {
                let (di, dq) = train_targets[k];
                let offset_syms = k as isize - (sync_len - 1);
                let sym_pos = sync_end_pos + (offset_syms as f64) * sps;
                let min_tap = sym_pos - (eq.ffe_pre as f64) * eq.ffe_step_syms * sps;
                let max_tap = sym_pos + (n_ffe - 1 - eq.ffe_pre) as f64 * eq.ffe_step_syms * sps;
                if min_tap < 4.0 || (max_tap.ceil() as usize) + 5 >= self.bb_re.len() {
                    continue;
                }

                let local_phase = phase_hat + (offset_syms as f64) * freq_hat;
                let cos_p = (-local_phase).cos() as f32;
                let sin_p = (-local_phase).sin() as f32;

                // Feedforward `T/2`-spaced taps (`-4.0 .. +8.0` symbols).
                for m in 0..n_ffe {
                    let tap_pos =
                        sym_pos + (m as isize - eq.ffe_pre as isize) as f64 * eq.ffe_step_syms * sps;
                    let (zi, zq) = self.sample_bb(tap_pos);
                    u_re[m] = ((zi * cos_p - zq * sin_p) * inv_g) as f64;
                    u_im[m] = ((zi * sin_p + zq * cos_p) * inv_g) as f64;
                }
                // Decision-feedback `T`-spaced taps (`d[k-1] .. d[k-24]`).
                for j in 0..n_dfe {
                    let (pi, pq) = train_targets[k - 1 - j];
                    u_re[n_ffe + j] = pi as f64;
                    u_im[n_ffe + j] = pq as f64;
                }

                // Accumulate lower triangle of Hermitian `R += u * u^H` and `p += u * conj(d)`.
                let dr = di as f64;
                let di_f = dq as f64;
                for i in 0..l_tot {
                    let ur_i = u_re[i];
                    let ui_i = u_im[i];
                    p_re[i] += ur_i * dr + ui_i * di_f;
                    p_im[i] += ui_i * dr - ur_i * di_f;
                    let row = i * l_tot;
                    for j in 0..=i {
                        let ur_j = u_re[j];
                        let ui_j = u_im[j];
                        r_re[row + j] += ur_i * ur_j + ui_i * ui_j;
                        r_im[row + j] += ui_i * ur_j - ur_i * ui_j;
                    }
                }
                n_eq += 1;
            }

            if n_eq >= l_tot {
                // Mirror upper triangle & apply calibrated diagonal ridge loading (prevents noise
                // blow-up in deep rolloff notches while keeping <0.2% passband bias).
                let mut ffe_diag_sum = 0.0f64;
                for i in 0..n_ffe {
                    ffe_diag_sum += r_re[i * l_tot + i];
                }
                let mean_ffe_diag = (ffe_diag_sum / n_ffe as f64).max(1.0);
                let lambda_ffe = (0.0018 * mean_ffe_diag).max(1e-4);
                let lambda_dfe = (0.0004 * n_eq as f64).max(1e-4);

                for i in 0..l_tot {
                    r_re[i * l_tot + i] += if i < n_ffe { lambda_ffe } else { lambda_dfe };
                    r_im[i * l_tot + i] = 0.0;
                    for j in 0..i {
                        r_re[j * l_tot + i] = r_re[i * l_tot + j];
                        r_im[j * l_tot + i] = -r_im[i * l_tot + j];
                    }
                }

                if let Some((w_re, w_im)) =
                    solve_hermitian_cholesky(l_tot, &r_re, &r_im, &p_re, &p_im)
                {
                    eq.ffe_re.copy_from_slice(&w_re[..n_ffe]);
                    eq.ffe_im.copy_from_slice(&w_im[..n_ffe]);
                    eq.dfe_re.copy_from_slice(&w_re[n_ffe..]);
                    eq.dfe_im.copy_from_slice(&w_im[n_ffe..]);
                }
            }

            // Post-equalization unbiased MMSE gain scaling & fine residual CFO/phase refinement
            // over the clean interior training equations (eliminates initial header EVM transient!).
            let k_mid_idx = (k_start + k_end) / 2;
            let mut c1_re = 0.0f64;
            let mut c1_im = 0.0f64;
            let mut c2_re = 0.0f64;
            let mut c2_im = 0.0f64;
            let mut m1_sum = 0.0f64;
            let mut m1_cnt = 0usize;
            let mut m2_sum = 0.0f64;
            let mut m2_cnt = 0usize;
            let mut gain_num = 0.0f64;
            let mut gain_den = 0.0f64;

            for k in k_start..k_end {
                let (di, dq) = train_targets[k];
                let offset_syms = k as isize - (sync_len - 1);
                let sym_pos = sync_end_pos + (offset_syms as f64) * sps;
                let min_tap = sym_pos - (eq.ffe_pre as f64) * eq.ffe_step_syms * sps;
                let max_tap = sym_pos + (n_ffe - 1 - eq.ffe_pre) as f64 * eq.ffe_step_syms * sps;
                if min_tap < 4.0 || (max_tap.ceil() as usize) + 5 >= self.bb_re.len() {
                    continue;
                }
                let local_phase = phase_hat + (offset_syms as f64) * freq_hat;
                let cos_p = (-local_phase).cos() as f32;
                let sin_p = (-local_phase).sin() as f32;

                let mut yi = 0.0f32;
                let mut yq = 0.0f32;
                for m in 0..n_ffe {
                    let tap_pos =
                        sym_pos + (m as isize - eq.ffe_pre as isize) as f64 * eq.ffe_step_syms * sps;
                    let (zi, zq) = self.sample_bb(tap_pos);
                    let ri = (zi * cos_p - zq * sin_p) * inv_g;
                    let rq = (zi * sin_p + zq * cos_p) * inv_g;
                    yi += eq.ffe_re[m] * ri - eq.ffe_im[m] * rq;
                    yq += eq.ffe_re[m] * rq + eq.ffe_im[m] * ri;
                }
                for j in 0..n_dfe {
                    let (pi, pq) = train_targets[k - 1 - j];
                    yi += eq.dfe_re[j] * pi - eq.dfe_im[j] * pq;
                    yq += eq.dfe_re[j] * pq + eq.dfe_im[j] * pi;
                }
                // z_k = y[k] * conj(d[k])
                let zr = yi as f64 * di as f64 + yq as f64 * dq as f64;
                let zi = yq as f64 * di as f64 - yi as f64 * dq as f64;
                gain_num += zr;
                gain_den += (di * di + dq * dq) as f64;
                if k < k_mid_idx {
                    c1_re += zr;
                    c1_im += zi;
                    m1_sum += k as f64;
                    m1_cnt += 1;
                } else {
                    c2_re += zr;
                    c2_im += zi;
                    m2_sum += k as f64;
                    m2_cnt += 1;
                }
            }

            // Unbiased MMSE normalization (`y / alpha`) removes ridge-regularization radial shrinkage.
            if gain_den > 1.0 {
                let alpha = (gain_num / gain_den).clamp(0.85, 1.15) as f32;
                let inv_alpha = 1.0 / alpha;
                for v in &mut eq.ffe_re {
                    *v *= inv_alpha;
                }
                for v in &mut eq.ffe_im {
                    *v *= inv_alpha;
                }
                for v in &mut eq.dfe_re {
                    *v *= inv_alpha;
                }
                for v in &mut eq.dfe_im {
                    *v *= inv_alpha;
                }
            }

            let mut freq_corr = 0.0f64;
            let mut hdr_phase_corr = 0.0f64;
            if m1_cnt >= 16 && m2_cnt >= 16 {
                let ph1 = c1_im.atan2(c1_re);
                let ph2 = c2_im.atan2(c2_re);
                let mut dph = ph2 - ph1;
                while dph > std::f64::consts::PI {
                    dph -= TAU;
                }
                while dph < -std::f64::consts::PI {
                    dph += TAU;
                }
                let m1 = m1_sum / m1_cnt as f64;
                let m2 = m2_sum / m2_cnt as f64;
                let span = (m2 - m1).max(1.0);
                freq_corr = (dph / span).clamp(-0.008, 0.008);
                let k_mid = 0.5 * (m1 + m2);
                let k_hdr = train_targets.len() as f64;
                let mean_ph = (c1_im + c2_im).atan2(c1_re + c2_re);
                hdr_phase_corr = mean_ph + (k_hdr - k_mid) * freq_corr;
            }

            // Seed DFE shift register with the exact last 24 known training symbols so symbol 0
            // of the frame header starts with zero transient!
            for j in 0..n_dfe {
                eq.dfe_hist[j] = train_targets[train_targets.len() - 1 - j];
            }
            return (eq, hdr_phase_corr, freq_corr);
        }

        // Legacy voiceband 9-tap symbol-spaced complex NLMS trainer.
        let mu = 0.18f32;
        let mut x_re = [0.0f32; LEGACY_EQ_TAPS];
        let mut x_im = [0.0f32; LEGACY_EQ_TAPS];
        for _pass in 0..40 {
            for (k, &(di, dq)) in train_targets.iter().enumerate() {
                let offset_syms = k as isize - (sync_len - 1);
                let sym_pos = sync_end_pos + (offset_syms as f64) * sps;
                if sym_pos < (LEGACY_EQ_HALF as f64) * sps + 4.0 {
                    continue;
                }
                let local_phase = phase_hat + (offset_syms as f64) * freq_hat;
                let cos_p = (-local_phase).cos() as f32;
                let sin_p = (-local_phase).sin() as f32;

                let mut x_pow = 0.0f32;
                for m in 0..LEGACY_EQ_TAPS {
                    let tap_pos = sym_pos + (m as isize - LEGACY_EQ_HALF as isize) as f64 * sps;
                    if tap_pos >= 4.0 && (tap_pos.ceil() as usize) + 5 < self.bb_re.len() {
                        let (zi, zq) = self.sample_bb(tap_pos);
                        let ri = (zi * cos_p - zq * sin_p) * inv_g;
                        let rq = (zi * sin_p + zq * cos_p) * inv_g;
                        x_re[m] = ri;
                        x_im[m] = rq;
                        x_pow += ri * ri + rq * rq;
                    } else {
                        x_re[m] = 0.0;
                        x_im[m] = 0.0;
                    }
                }
                let mut yi = 0.0f32;
                let mut yq = 0.0f32;
                for m in 0..LEGACY_EQ_TAPS {
                    yi += eq.ffe_re[m] * x_re[m] - eq.ffe_im[m] * x_im[m];
                    yq += eq.ffe_re[m] * x_im[m] + eq.ffe_im[m] * x_re[m];
                }
                let ei = di - yi;
                let eq_err = dq - yq;
                let step = mu / (x_pow + 0.5);
                for m in 0..LEGACY_EQ_TAPS {
                    eq.ffe_re[m] += step * (ei * x_re[m] + eq_err * x_im[m]);
                    eq.ffe_im[m] += step * (eq_err * x_re[m] - ei * x_im[m]);
                }
            }
        }
        (eq, 0.0, 0.0)
    }

    /// Process one data symbol using adaptive FFE/DFE equalizer, 2nd-order Costas PLL,
    /// decision-directed baseband AGC, and zero-self-noise Mueller-Müller TED.
    #[allow(clippy::too_many_arguments)]
    fn step_tracking_symbol(
        &self,
        sample_pos: &mut f64,
        sps_est: &mut f64,
        phase_hat: &mut f64,
        freq_hat: &mut f64,
        gain_hat: &mut f32,
        eq: &mut QamEqualizer,
        prev_phase_state: &mut u8,
        prev_y: &mut (f32, f32),
        prev_c: &mut (f32, f32),
    ) -> (u8, ConstellationPoint) {
        let sps = self.profile.samples_per_symbol as f64;
        let inv_g = 1.0 / (*gain_hat).max(1e-5);
        let cos_p = (-*phase_hat).cos() as f32;
        let sin_p = (-*phase_hat).sin() as f32;

        // Collect FFE inputs around `sample_pos` and apply FFE + DFE.
        let n_ffe = eq.ffe_taps;
        let mut x_re = [0.0f32; VX1_FFE_TAPS];
        let mut x_im = [0.0f32; VX1_FFE_TAPS];
        let mut x_pow = 0.0f32;
        let mut yi = 0.0f32;
        let mut yq = 0.0f32;

        for m in 0..n_ffe {
            let tap_pos = (*sample_pos
                + (m as isize - eq.ffe_pre as isize) as f64 * eq.ffe_step_syms * *sps_est)
                .max(0.0);
            let (zi, zq) = self.sample_bb(tap_pos);
            let ri = (zi * cos_p - zq * sin_p) * inv_g;
            let rq = (zi * sin_p + zq * cos_p) * inv_g;
            x_re[m] = ri;
            x_im[m] = rq;
            x_pow += ri * ri + rq * rq;
            yi += eq.ffe_re[m] * ri - eq.ffe_im[m] * rq;
            yq += eq.ffe_re[m] * rq + eq.ffe_im[m] * ri;
        }

        let mut dfe_pow = 0.0f32;
        for j in 0..eq.dfe_taps {
            let (hi, hq) = eq.dfe_hist[j];
            dfe_pow += hi * hi + hq * hq;
            yi += eq.dfe_re[j] * hi - eq.dfe_im[j] * hq;
            yq += eq.dfe_re[j] * hq + eq.dfe_im[j] * hi;
        }

        let (sym_bits, next_phase_state, (ci, cq), pt) =
            self.decide_symbol(yi, yq, *prev_phase_state);
        *prev_phase_state = next_phase_state;

        let wideband_vx1 = self.profile.is_wideband_vx1();
        let (ffe_mu, dfe_mu, pll_kp, pll_ki, ted_kp, ted_ki, agc_kp) = if wideband_vx1 {
            match self.profile.scheme {
                QamScheme::Cross32 => (
                    0.0005f32, 0.0012f32, 0.028f64, 0.0006f64, 0.014f64, 0.00025f64, 0.020f32,
                ),
                _ => (
                    0.0008f32, 0.0016f32, 0.036f64, 0.0008f64, 0.018f64, 0.00035f64, 0.030f32,
                ),
            }
        } else {
            (0.004f32, 0.0f32, 0.045f64, 0.0012f64, 0.025f64, 0.0005f64, 0.045f32)
        };

        // Decision-directed equalizer tracking (outlier-guarded on wideband V.X1 so a noise spike
        // never perturbs the Cholesky MMSE solution or causes DFE tap walk).
        let ei = ci - yi;
        let eq_err = cq - yq;
        let adapt_eq = !wideband_vx1 || pt.evm < 0.35;
        if adapt_eq {
            let ffe_step = ffe_mu / (x_pow + 0.5);
            for m in 0..n_ffe {
                // Keep center tap anchored so FFE tracks ISI without fighting `gain_hat` or PLL.
                if m != eq.ffe_pre {
                    eq.ffe_re[m] =
                        (eq.ffe_re[m] + ffe_step * (ei * x_re[m] + eq_err * x_im[m])).clamp(-6.0, 6.0);
                    eq.ffe_im[m] =
                        (eq.ffe_im[m] + ffe_step * (eq_err * x_re[m] - ei * x_im[m])).clamp(-6.0, 6.0);
                }
            }
            if eq.dfe_taps > 0 && dfe_mu > 0.0 {
                let dfe_step = dfe_mu / (dfe_pow + 0.5);
                for j in 0..eq.dfe_taps {
                    let (hi, hq) = eq.dfe_hist[j];
                    eq.dfe_re[j] =
                        (eq.dfe_re[j] + dfe_step * (ei * hi + eq_err * hq)).clamp(-4.0, 4.0);
                    eq.dfe_im[j] =
                        (eq.dfe_im[j] + dfe_step * (eq_err * hi - ei * hq)).clamp(-4.0, 4.0);
                }
            }
        }

        // Advance DFE feedback history AFTER using `c[n-1..n-dfe_taps]` for symbol `n`!
        eq.push_dfe_decision((ci, cq));

        // 2nd-order decision-directed Costas carrier phase & frequency loop + ML-weighted radial AGC.
        let c_pow_exact = (ci * ci + cq * cq).max(1e-4);
        let loop_trust = !wideband_vx1 || pt.evm < 0.45;
        let phase_err = (((yq * ci - yi * cq) / c_pow_exact.max(0.15)) as f64).clamp(-0.5, 0.5);
        if loop_trust {
            *freq_hat = (*freq_hat + pll_ki * phase_err).clamp(-0.05, 0.05);
            *phase_hat += pll_kp * phase_err + *freq_hat;

            let amp_err = ((yi * ci + yq * cq) - c_pow_exact).clamp(-0.35, 0.35);
            *gain_hat = (*gain_hat * (1.0 + agc_kp * amp_err)).max(1e-5);
        } else {
            *phase_hat += *freq_hat;
        }

        // Decision-Directed Mueller-Müller Timing Error Detector (zero pattern self-noise on 16/32-QAM!).
        let mm_raw =
            ((prev_c.0 * yi + prev_c.1 * yq) - (ci * prev_y.0 + cq * prev_y.1)) as f64;
        let mm_norm = ((ci * ci + cq * cq + prev_c.0 * prev_c.0 + prev_c.1 * prev_c.1) as f64)
            .max(0.5);
        let e_mm = if loop_trust {
            (mm_raw / mm_norm).clamp(-0.8, 0.8)
        } else {
            0.0
        };

        let max_drift = sps * 0.002;
        *sps_est = (*sps_est + ted_ki * sps * e_mm).clamp(sps - max_drift, sps + max_drift);
        let prop_corr = (ted_kp * sps * e_mm).clamp(-0.15, 0.15);

        *prev_y = (yi, yq);
        *prev_c = (ci, cq);
        *sample_pos += *sps_est + prop_corr;

        (sym_bits, pt)
    }
}

impl ModemDemodulator for QamDemodulator {
    fn process_samples(&mut self, samples: &[f32]) -> DemodOutput {
        self.push_and_match_filter(samples);

        let sps = self.profile.samples_per_symbol;
        let bps = self.profile.bits_per_symbol;
        let sync_span = (SYNC_SIGNS.len() - 1) * sps;
        let wideband_vx1 = self.profile.is_wideband_vx1();
        let eq_post_syms = if wideband_vx1 {
            ((VX1_FFE_POST as f64) * 0.5).ceil() as usize
        } else {
            LEGACY_EQ_HALF
        };
        let eq_pre_syms = if wideband_vx1 {
            ((VX1_FFE_PRE as f64) * 0.5).ceil() as usize
        } else {
            LEGACY_EQ_HALF
        };
        let mut frames = Vec::new();
        let mut constellation_points = Vec::new();
        let mut new_sync_locks = 0u64;
        let mut new_header_errors = 0u64;

        loop {
            let cur_state =
                std::mem::replace(&mut self.state, QamRxState::Searching { pending_lock: None });
            match cur_state {
                QamRxState::Searching { mut pending_lock } => {
                    if let Some((best_pos, _score, _ph, _g)) = pending_lock {
                        // Wait until both the peak-pick window AND the full equalizer training
                        // sequence (plus FFE post-cursor lookahead + 8-tap sinc margin) are buffered!
                        let needed_end =
                            best_pos + (self.train_syms.len() + eq_post_syms + 2) * sps + 10;
                        if self.read_pos >= best_pos + (sps / 2).max(2) {
                            if self.bb_re.len() <= needed_end {
                                self.state = QamRxState::Searching { pending_lock };
                                break;
                            }
                            // Refine peak to 1-sample resolution around `best_pos`.
                            let lo = best_pos.saturating_sub(self.search_step).max(sync_span);
                            let hi = (best_pos + self.search_step).min(self.bb_re.len() - 1);
                            let mut ref_pos = best_pos;
                            let mut ref_score = -1.0f32;
                            let mut ref_phase = 0.0f64;
                            let mut ref_gain = 1.0f32;
                            for p in lo..=hi {
                                let (nc, ph, g, _) = self.sync_correlate(p);
                                if nc > ref_score {
                                    ref_score = nc;
                                    ref_pos = p;
                                    ref_phase = ph;
                                    ref_gain = g;
                                }
                            }

                            // 3-point parabolic sub-sample peak refinement (critical at `sps = 3`!).
                            let mut ref_pos_f = ref_pos as f64;
                            if ref_pos > sync_span + 1 && ref_pos + 2 < self.bb_re.len() {
                                let y_m = self.sync_correlate(ref_pos - 1).0 as f64;
                                let y_0 = ref_score as f64;
                                let y_p = self.sync_correlate(ref_pos + 1).0 as f64;
                                let denom = y_m - 2.0 * y_0 + y_p;
                                if denom < -1e-6 {
                                    let delta = (0.5 * (y_m - y_p) / denom).clamp(-0.5, 0.5);
                                    ref_pos_f += delta;
                                    let (_, ph_f, g_f, _) = self.sync_correlate_frac(ref_pos_f);
                                    ref_phase = ph_f;
                                    ref_gain = g_f;
                                }
                            }

                            // Estimate carrier frequency offset and train the FFE/DFE equalizer.
                            let gain_clean = ref_gain.max(1e-4);
                            let init_freq_coarse = self.estimate_initial_freq_offset(ref_pos_f);
                            let (eq, hdr_phase_corr, freq_corr) = self.train_equalizer(
                                ref_pos_f,
                                ref_phase,
                                init_freq_coarse,
                                gain_clean,
                            );

                            let advance_syms = self.train_syms.len() + 1;
                            let first_header_pos = ref_pos_f + (advance_syms * sps) as f64;
                            let first_header_phase =
                                ref_phase + (advance_syms as f64) * init_freq_coarse + hdr_phase_corr;
                            let init_freq = (init_freq_coarse + freq_corr).clamp(-0.05, 0.05);
                            let last_y = *self.train_syms.last().unwrap_or(&(INV_SQRT2, INV_SQRT2));
                            self.state = QamRxState::ReceivingHeader {
                                sample_pos: first_header_pos,
                                sps_est: sps as f64,
                                phase_hat: first_header_phase,
                                freq_hat: init_freq,
                                gain_hat: gain_clean,
                                eq,
                                prev_phase_state: 0,
                                prev_y: last_y,
                                prev_c: last_y,
                                bits: Vec::with_capacity(HEADER_LEN * 8),
                            };
                            new_sync_locks += 1;
                            continue;
                        }
                    }

                    if self.read_pos < sync_span {
                        self.read_pos = sync_span;
                    }
                    if self.read_pos >= self.bb_re.len() {
                        self.state = QamRxState::Searching { pending_lock };
                        break;
                    }

                    let pwr = self.bb_re[self.read_pos] * self.bb_re[self.read_pos]
                        + self.bb_im[self.read_pos] * self.bb_im[self.read_pos];
                    if pwr < self.squelch_power && pending_lock.is_none() {
                        self.carrier_detect = false;
                        self.read_pos += (sps / 4).max(self.search_step);
                        self.state = QamRxState::Searching { pending_lock };
                        continue;
                    }

                    let (norm_corr, phase_rad, gain, avg_pwr) = self.sync_correlate(self.read_pos);
                    self.carrier_detect = avg_pwr >= self.squelch_power;

                    let sync_thresh = if wideband_vx1 { 0.76 } else { 0.78 };
                    if avg_pwr >= self.squelch_power && norm_corr >= sync_thresh {
                        match pending_lock {
                            Some((ref mut bp, ref mut bs, ref mut bph, ref mut bg)) => {
                                if norm_corr > *bs {
                                    *bp = self.read_pos;
                                    *bs = norm_corr;
                                    *bph = phase_rad;
                                    *bg = gain;
                                }
                            }
                            None => {
                                pending_lock = Some((self.read_pos, norm_corr, phase_rad, gain));
                            }
                        }
                    }

                    self.read_pos += self.search_step;
                    self.state = QamRxState::Searching { pending_lock };
                }

                QamRxState::ReceivingHeader {
                    mut sample_pos,
                    mut sps_est,
                    mut phase_hat,
                    mut freq_hat,
                    mut gain_hat,
                    mut eq,
                    mut prev_phase_state,
                    mut prev_y,
                    mut prev_c,
                    mut bits,
                } => {
                    let lookahead = (eq.post_span_syms() + 1) * sps + 6;
                    if (sample_pos.ceil() as usize) + lookahead >= self.bb_re.len() {
                        self.state = QamRxState::ReceivingHeader {
                            sample_pos,
                            sps_est,
                            phase_hat,
                            freq_hat,
                            gain_hat,
                            eq,
                            prev_phase_state,
                            prev_y,
                            prev_c,
                            bits,
                        };
                        break;
                    }

                    let (sym_bits, pt) = self.step_tracking_symbol(
                        &mut sample_pos,
                        &mut sps_est,
                        &mut phase_hat,
                        &mut freq_hat,
                        &mut gain_hat,
                        &mut eq,
                        &mut prev_phase_state,
                        &mut prev_y,
                        &mut prev_c,
                    );
                    self.carrier_detect = true;
                    constellation_points.push(pt);
                    for b in (0..bps).rev() {
                        bits.push((sym_bits >> b) & 1);
                    }

                    if bits.len() >= HEADER_LEN * 8 {
                        let leftover_bits = bits.split_off(HEADER_LEN * 8);
                        let hdr_bytes = bits_to_bytes(&bits);
                        let hdr_arr: [u8; HEADER_LEN] = hdr_bytes[..HEADER_LEN].try_into().unwrap();
                        if let Some(header) = parse_header(&hdr_arr) {
                            let total_bytes = header.payload_len + CRC32_LEN;
                            let mut payload_bits = Vec::with_capacity(total_bytes * 8 + bps);
                            payload_bits.extend_from_slice(&leftover_bits);
                            self.state = QamRxState::ReceivingPayload {
                                header,
                                total_bytes,
                                sample_pos,
                                sps_est,
                                phase_hat,
                                freq_hat,
                                gain_hat,
                                eq,
                                prev_phase_state,
                                prev_y,
                                prev_c,
                                bits: payload_bits,
                            };
                        } else {
                            new_header_errors += 1;
                            self.read_pos = (sample_pos as usize).min(self.bb_re.len());
                            self.state = QamRxState::Searching { pending_lock: None };
                        }
                    } else {
                        self.state = QamRxState::ReceivingHeader {
                            sample_pos,
                            sps_est,
                            phase_hat,
                            freq_hat,
                            gain_hat,
                            eq,
                            prev_phase_state,
                            prev_y,
                            prev_c,
                            bits,
                        };
                    }
                }

                QamRxState::ReceivingPayload {
                    header,
                    total_bytes,
                    mut sample_pos,
                    mut sps_est,
                    mut phase_hat,
                    mut freq_hat,
                    mut gain_hat,
                    mut eq,
                    mut prev_phase_state,
                    mut prev_y,
                    mut prev_c,
                    mut bits,
                } => {
                    let lookahead = (eq.post_span_syms() + 1) * sps + 6;
                    if (sample_pos.ceil() as usize) + lookahead >= self.bb_re.len() {
                        self.state = QamRxState::ReceivingPayload {
                            header,
                            total_bytes,
                            sample_pos,
                            sps_est,
                            phase_hat,
                            freq_hat,
                            gain_hat,
                            eq,
                            prev_phase_state,
                            prev_y,
                            prev_c,
                            bits,
                        };
                        break;
                    }

                    let (sym_bits, pt) = self.step_tracking_symbol(
                        &mut sample_pos,
                        &mut sps_est,
                        &mut phase_hat,
                        &mut freq_hat,
                        &mut gain_hat,
                        &mut eq,
                        &mut prev_phase_state,
                        &mut prev_y,
                        &mut prev_c,
                    );
                    self.carrier_detect = true;
                    constellation_points.push(pt);
                    for b in (0..bps).rev() {
                        bits.push((sym_bits >> b) & 1);
                    }

                    if bits.len() >= total_bytes * 8 {
                        let body = bits_to_bytes(&bits[..total_bytes * 8]);
                        let (payload, crc_ok) =
                            decode_body(header, &body, self.profile.scrambler);
                        let total_syms = CLOCK_WAKE_SYMS
                            + SYNC_SIGNS.len()
                            + self.train_syms.len()
                            + ((HEADER_LEN + header.payload_len + CRC32_LEN) * 8).div_ceil(bps);
                        let airtime_ms = (total_syms as f32
                            / self.profile.preset.baud_rate() as f32)
                            * 1000.0;
                        frames.push(DecodedFrame {
                            flags: header.flags,
                            payload,
                            crc_ok,
                            airtime_ms,
                        });
                        self.read_pos = (sample_pos as usize).min(self.bb_re.len());
                        self.state = QamRxState::Searching { pending_lock: None };
                    } else {
                        self.state = QamRxState::ReceivingPayload {
                            header,
                            total_bytes,
                            sample_pos,
                            sps_est,
                            phase_hat,
                            freq_hat,
                            gain_hat,
                            eq,
                            prev_phase_state,
                            prev_y,
                            prev_c,
                            bits,
                        };
                    }
                }
            }
        }

        // Compact old baseband samples once far past sync_span.
        let keep_floor = match &self.state {
            QamRxState::Searching { pending_lock } => {
                let p = pending_lock.map(|(bp, _, _, _)| bp).unwrap_or(self.read_pos);
                p.saturating_sub(sync_span + (eq_pre_syms + 8) * sps + 8)
            }
            QamRxState::ReceivingHeader { sample_pos, eq, .. }
            | QamRxState::ReceivingPayload { sample_pos, eq, .. } => {
                (*sample_pos as usize).saturating_sub((eq.pre_span_syms() + 2) * sps + 8)
            }
        };
        if keep_floor > 4096 {
            self.bb_re.drain(0..keep_floor);
            self.bb_im.drain(0..keep_floor);
            self.read_pos = self.read_pos.saturating_sub(keep_floor);
            match &mut self.state {
                QamRxState::Searching {
                    pending_lock: Some((ref mut bp, _, _, _)),
                } => {
                    *bp = bp.saturating_sub(keep_floor);
                }
                QamRxState::ReceivingHeader {
                    ref mut sample_pos, ..
                }
                | QamRxState::ReceivingPayload {
                    ref mut sample_pos, ..
                } => {
                    *sample_pos -= keep_floor as f64;
                }
                _ => {}
            }
        }

        DemodOutput {
            frames,
            constellation_points,
            carrier_detect: self.carrier_detect,
            new_sync_locks,
            new_header_errors,
            channel_diag: None,
        }
    }
}

#[inline]
fn dot_complex_real_fir(re: &[f32], im: &[f32], taps: &[f32]) -> (f32, f32) {
    let mut r = [0.0f32; 8];
    let mut i = [0.0f32; 8];
    let rc = re.chunks_exact(8);
    let ic = im.chunks_exact(8);
    let tc = taps.chunks_exact(8);
    let r_rem = rc.remainder();
    let i_rem = ic.remainder();
    let t_rem = tc.remainder();
    for ((rb, ib), tb) in rc.zip(ic).zip(tc) {
        for k in 0..8 {
            let t = tb[k];
            r[k] += rb[k] * t;
            i[k] += ib[k] * t;
        }
    }
    let mut z_re = ((r[0] + r[1]) + (r[2] + r[3])) + ((r[4] + r[5]) + (r[6] + r[7]));
    let mut z_im = ((i[0] + i[1]) + (i[2] + i[3])) + ((i[4] + i[5]) + (i[6] + i[7]));
    for ((&rv, &iv), &tv) in r_rem.iter().zip(i_rem.iter()).zip(t_rem.iter()) {
        z_re += rv * tv;
        z_im += iv * tv;
    }
    (z_re, z_im)
}

#[inline]
fn quadrant_of(i: f32, q: f32) -> u8 {
    match (i >= 0.0, q >= 0.0) {
        (true, true) => 0,
        (false, true) => 1,
        (false, false) => 2,
        (true, false) => 3,
    }
}

fn bits_to_bytes(bits: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bits.len() / 8);
    for chunk in bits.as_chunks::<8>().0 {
        let mut b = 0u8;
        for &bit in chunk {
            b = (b << 1) | (bit & 1);
        }
        out.push(b);
    }
    out
}
