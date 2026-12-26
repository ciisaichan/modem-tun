//! Authentic narrowband Continuous-Phase FSK (CPFSK) engine for Bell 103, ITU-T V.21,
//! and Bell 202 (matching real telephone frequencies and `minimodem` FSK standards).
//!
//! RX architecture:
//! 1. Complex baseband downconversion by `fc = (f_mark + f_space) / 2`
//! 2. Linear-phase Blackman-windowed FIR low-pass filter (provides >55 dB FDD band isolation)
//! 3. Quadrature conjugate phase discriminator (`atan2(Im(z[n] * z*[n-1]), Re(...))`)
//! 4. Peak-eye preamble & 32-bit sync word timing lock + early-late drift tracker

use std::f64::consts::TAU;

use crate::config::ModemPreset;
use crate::dsp::framing::{decode_body, encode_frame, parse_header, FrameHeader, CRC32_LEN, HEADER_LEN};
use crate::dsp::modem::{DecodedFrame, DemodOutput, ModemDemodulator, ModemModulator};
use crate::dsp::rrc::design_lowpass_fir;
use crate::dsp::scrambler::ScramblerKind;
use crate::dsp::{SAMPLE_RATE, SYNC_WORD};
use crate::telemetry::ConstellationPoint;

const PREAMBLE_BITS: usize = 32;
const GUARD_BITS: usize = 2;

/// Authentic narrowband FSK standard specification for one TX or RX direction.
#[derive(Clone, Debug)]
pub struct FskProfile {
    pub preset: ModemPreset,
    pub sample_rate: u32,
    pub samples_per_symbol: usize,
    /// Binary `0` (Space) tone frequency in Hz.
    pub space_hz: f32,
    /// Binary `1` (Mark) tone frequency in Hz.
    pub mark_hz: f32,
    /// Baseband LPF cutoff in Hz for channel isolation.
    pub lpf_cutoff_hz: f64,
    /// Number of taps for the complex baseband LPF.
    pub lpf_taps: usize,
}

impl FskProfile {
    /// Build an authentic Bell 103 / V.21 / Bell 202 profile.
    ///
    /// - **Bell 103 (300 Bd)**: Originate `1070 (0) / 1270 (1) Hz`, Answer `2025 (0) / 2225 (1) Hz`
    /// - **ITU-T V.21 (300 Bd)**: Originate `1180 (0) / 980 (1) Hz`, Answer `1850 (0) / 1650 (1) Hz`
    /// - **Bell 202 (1200 Bd)**: `2200 (0) / 1200 (1) Hz`
    pub fn for_standard(preset: ModemPreset, use_high_band: bool) -> Self {
        match (preset, use_high_band) {
            (ModemPreset::Bell103, false) => Self {
                preset,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 300) as usize,
                space_hz: 1070.0,
                mark_hz: 1270.0,
                lpf_cutoff_hz: 280.0,
                lpf_taps: 161,
            },
            (ModemPreset::Bell103, true) => Self {
                preset,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 300) as usize,
                space_hz: 2025.0,
                mark_hz: 2225.0,
                lpf_cutoff_hz: 280.0,
                lpf_taps: 161,
            },
            (ModemPreset::V21, false) => Self {
                preset,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 300) as usize,
                space_hz: 1180.0,
                mark_hz: 980.0,
                lpf_cutoff_hz: 260.0,
                lpf_taps: 181,
            },
            (ModemPreset::V21, true) => Self {
                preset,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 300) as usize,
                space_hz: 1850.0,
                mark_hz: 1650.0,
                lpf_cutoff_hz: 260.0,
                lpf_taps: 181,
            },
            // Bell 202 (1200 bps AFSK: 1200 Hz Mark / 2200 Hz Space)
            _ => Self {
                preset: ModemPreset::Bell202,
                sample_rate: SAMPLE_RATE,
                samples_per_symbol: (SAMPLE_RATE / 1200) as usize,
                space_hz: 2200.0,
                mark_hz: 1200.0,
                lpf_cutoff_hz: 950.0,
                lpf_taps: 65,
            },
        }
    }

    pub fn center_hz(&self) -> f64 {
        (self.mark_hz as f64 + self.space_hz as f64) * 0.5
    }

    /// Signed half-deviation `(mark - space) / 2` in Hz (positive for Bell 103, negative for V.21 / Bell 202).
    pub fn signed_half_dev_hz(&self) -> f64 {
        (self.mark_hz as f64 - self.space_hz as f64) * 0.5
    }
}

/// Narrowband CPFSK burst modulator.
pub struct FskModulator {
    profile: FskProfile,
    phase: f64,
    amplitude: f32,
}

impl FskModulator {
    pub fn new(profile: FskProfile) -> Self {
        Self {
            profile,
            phase: 0.0,
            amplitude: 0.72,
        }
    }
}

impl ModemModulator for FskModulator {
    fn modulate_frame(&mut self, flags: u8, payload: &[u8]) -> Vec<f32> {
        let frame_bytes = encode_frame(flags, payload, ScramblerKind::Lfsr9);
        let total_bits = GUARD_BITS + PREAMBLE_BITS + 32 + frame_bytes.len() * 8 + GUARD_BITS;
        let mut bits = Vec::with_capacity(total_bits);

        // Leading Mark carrier guard (raised-cosine ramp-in).
        bits.extend(std::iter::repeat_n(1u8, GUARD_BITS));

        // 32-bit alternating preamble (`1, 0, 1, 0, ...`).
        for i in 0..PREAMBLE_BITS {
            bits.push(if i.is_multiple_of(2) { 1 } else { 0 });
        }

        // 32-bit sync word (MSB-first).
        for shift in (0..32).rev() {
            bits.push(((SYNC_WORD >> shift) & 1) as u8);
        }

        // Framed header + scrambled payload + CRC-32 (MSB-first).
        for &byte in &frame_bytes {
            for shift in (0..8).rev() {
                bits.push((byte >> shift) & 1);
            }
        }

        // Trailing Mark guard (raised-cosine ramp-out).
        bits.extend(std::iter::repeat_n(1u8, GUARD_BITS));

        let n = self.profile.samples_per_symbol;
        let sr = self.profile.sample_rate as f64;
        let mut out = Vec::with_capacity(bits.len() * n);

        for &bit in &bits {
            let freq = if bit == 1 {
                self.profile.mark_hz as f64
            } else {
                self.profile.space_hz as f64
            };
            let dphi = TAU * freq / sr;
            for _ in 0..n {
                out.push((self.phase.sin() as f32) * self.amplitude);
                self.phase += dphi;
                if self.phase >= TAU {
                    self.phase -= TAU;
                }
            }
        }

        // Smooth fade-in/fade-out strictly inside guard symbols.
        let ramp = (GUARD_BITS * n).min(out.len() / 2);
        for i in 0..ramp {
            let w = 0.5 * (1.0 - (std::f32::consts::PI * i as f32 / ramp as f32).cos());
            out[i] *= w;
            let tail = out.len() - 1 - i;
            out[tail] *= w;
        }
        out
    }
}

#[derive(Clone, Default)]
struct SyncSlot {
    shift_reg: u32,
    eye_ema: f32,
    bits_seen: u32,
}

enum RxState {
    Searching {
        pending_lock: Option<(usize, f32)>,
    },
    ReceivingHeader {
        bits: Vec<u8>,
        drift_cooldown: usize,
    },
    ReceivingPayload {
        header: FrameHeader,
        total_bytes: usize,
        bits: Vec<u8>,
        drift_cooldown: usize,
    },
}

/// Complex baseband FM-discriminator FSK demodulator for Bell 103, ITU-T V.21, and Bell 202.
pub struct FskDemodulator {
    profile: FskProfile,
    /// Unit-phasor complex local oscillator (`cos(phase), sin(phase)`).
    lo_re: f64,
    lo_im: f64,
    lo_step_re: f64,
    lo_step_im: f64,
    lo_renorm_cnt: u32,
    /// Time-reversed LPF taps for contiguous SIMD-vectorized dot products.
    lpf_rev: Vec<f32>,
    /// Mirrored double-length complex delay lines (`2 * taps`) eliminating circular wrap branches.
    hist_re: Vec<f32>,
    hist_im: Vec<f32>,
    hist_pos: usize,
    /// Remaining non-zero FIR flush samples (`0` means delay line is identically zero).
    active_tail: usize,
    prev_z_re: f32,
    prev_z_im: f32,
    /// Normalized signed frequency discriminator output (`+1.0` = Mark, `-1.0` = Space).
    disc_buf: Vec<f32>,
    /// Baseband envelope amplitude `|z[n]|` for squelch / carrier detect.
    env_buf: Vec<f32>,
    read_pos: usize,
    search_step: usize,
    slots: Vec<SyncSlot>,
    state: RxState,
    carrier_detect: bool,
    squelch_env: f32,
}

impl FskDemodulator {
    pub fn new(profile: FskProfile) -> Self {
        let sr = profile.sample_rate as f64;
        let mut lpf_rev = design_lowpass_fir(profile.lpf_cutoff_hz, sr, profile.lpf_taps);
        lpf_rev.reverse();
        let taps = lpf_rev.len();
        let n = profile.samples_per_symbol;
        let search_step = if n >= 120 { 2 } else { 1 };
        let num_slots = n / search_step;
        let lo_dphi = TAU * profile.center_hz() / sr;

        Self {
            profile,
            lo_re: 1.0,
            lo_im: 0.0,
            lo_step_re: lo_dphi.cos(),
            lo_step_im: lo_dphi.sin(),
            lo_renorm_cnt: 0,
            lpf_rev,
            hist_re: vec![0.0; taps * 2],
            hist_im: vec![0.0; taps * 2],
            hist_pos: 0,
            active_tail: 0,
            prev_z_re: 0.0,
            prev_z_im: 0.0,
            disc_buf: Vec::with_capacity(8192),
            env_buf: Vec::with_capacity(8192),
            read_pos: 0,
            search_step,
            slots: vec![SyncSlot::default(); num_slots],
            state: RxState::Searching { pending_lock: None },
            carrier_detect: false,
            squelch_env: 0.015,
        }
    }

    /// Downconvert incoming real audio into complex baseband, low-pass filter, and run FM discriminator.
    fn push_and_discriminate(&mut self, samples: &[f32]) {
        if self.active_tail == 0 && samples.iter().all(|&x| x.abs() <= 1e-12) {
            self.prev_z_re = 0.0;
            self.prev_z_im = 0.0;
            self.disc_buf.resize(self.disc_buf.len() + samples.len(), 0.0);
            self.env_buf.resize(self.env_buf.len() + samples.len(), 0.0);
            return;
        }

        let taps = self.lpf_rev.len();
        let inv_half_dev = (self.profile.sample_rate as f64
            / (TAU * self.profile.signed_half_dev_hz())) as f32;
        self.disc_buf.reserve(samples.len());
        self.env_buf.reserve(samples.len());

        let mut lo_re = self.lo_re;
        let mut lo_im = self.lo_im;
        let step_re = self.lo_step_re;
        let step_im = self.lo_step_im;
        let mut renorm_cnt = self.lo_renorm_cnt;

        for &x in samples {
            if x.abs() <= 1e-12 {
                if self.active_tail == 0 {
                    self.prev_z_re = 0.0;
                    self.prev_z_im = 0.0;
                    self.disc_buf.push(0.0);
                    self.env_buf.push(0.0);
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
                let cos_lo = lo_re as f32;
                let sin_lo = lo_im as f32;
                // Complex downconversion `2 * x * exp(-j * lo_phase)`.
                let pos = self.hist_pos;
                let xr = 2.0 * x * cos_lo;
                let xi = -2.0 * x * sin_lo;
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

            // Contiguous 8-lane SIMD-friendly linear-phase FIR low-pass filter.
            let start = self.hist_pos + 1;
            let (z_re, z_im) = dot_complex_real_fir(
                &self.hist_re[start..start + taps],
                &self.hist_im[start..start + taps],
                &self.lpf_rev,
            );

            self.hist_pos += 1;
            if self.hist_pos >= taps {
                self.hist_pos = 0;
            }

            let env_sq = z_re * z_re + z_im * z_im;
            let (disc, env) = if env_sq <= 1e-24 {
                (0.0, 0.0)
            } else {
                let env = env_sq.sqrt();
                let dot = z_re * self.prev_z_re + z_im * self.prev_z_im;
                let cross = z_im * self.prev_z_re - z_re * self.prev_z_im;
                let dphi = cross.atan2(dot);
                ((dphi * inv_half_dev).clamp(-2.5, 2.5), env)
            };

            self.prev_z_re = z_re;
            self.prev_z_im = z_im;

            self.disc_buf.push(disc);
            self.env_buf.push(env);
        }

        self.lo_re = lo_re;
        self.lo_im = lo_im;
        self.lo_renorm_cnt = renorm_cnt;
    }

    /// Evaluate one symbol window `[pos .. pos + N]` using the settled center ~66% of the symbol.
    ///
    /// Returns `(bit, eye_strength, mean_env, constellation_point)`.
    #[inline]
    fn evaluate_symbol(&self, pos: usize) -> (u8, f32, f32, ConstellationPoint) {
        let n = self.profile.samples_per_symbol;
        let trim = n / 6;
        let start = pos + trim;
        let end = pos + n - trim;
        let count = (end - start).max(1) as f32;

        let mut sum_d = 0.0f32;
        let mut sum_e = 0.0f32;
        let mid = (start + end) / 2;
        let mut first_half = 0.0f32;
        let mut second_half = 0.0f32;

        for i in start..end {
            let d = self.disc_buf[i];
            sum_d += d;
            sum_e += self.env_buf[i];
            if i < mid {
                first_half += d;
            } else {
                second_half += d;
            }
        }

        let mean_d = sum_d / count;
        let mean_e = sum_e / count;
        let bit = if mean_d >= 0.0 { 1u8 } else { 0u8 };
        let eye = mean_d.abs();

        // Project onto bipolar constellation: X = normalized discriminator, Y = intra-symbol slope/jitter.
        let half_cnt = (mid - start).max(1) as f32;
        let slope_jitter = (second_half / half_cnt - first_half / half_cnt) * 0.45;
        let x = (mean_d * 0.75).clamp(-1.10, 1.10);
        let y = slope_jitter.clamp(-1.05, 1.05);
        let tx = if bit == 1 { 0.75 } else { -0.75 };
        let evm = (x - tx).hypot(y) / 0.75;

        (
            bit,
            eye,
            mean_e,
            ConstellationPoint {
                x,
                y,
                symbol: bit,
                evm,
            },
        )
    }

    #[inline]
    fn compute_timing_nudge(&self, center_eye: f32) -> isize {
        let n = self.profile.samples_per_symbol;
        if self.read_pos == 0 || self.read_pos + n + 1 >= self.disc_buf.len() {
            return 0;
        }
        let early_eye = self.evaluate_symbol(self.read_pos - 1).1;
        let late_eye = self.evaluate_symbol(self.read_pos + 1).1;
        if late_eye > center_eye * 1.06 && late_eye > early_eye {
            1
        } else if early_eye > center_eye * 1.06 && early_eye > late_eye {
            -1
        } else {
            0
        }
    }

    fn reset_slots(&mut self) {
        for s in &mut self.slots {
            s.shift_reg = 0;
            s.eye_ema = 0.0;
            s.bits_seen = 0;
        }
    }
}

impl ModemDemodulator for FskDemodulator {
    fn process_samples(&mut self, samples: &[f32]) -> DemodOutput {
        self.push_and_discriminate(samples);

        let n = self.profile.samples_per_symbol;
        let mut frames = Vec::new();
        let mut constellation_points = Vec::new();
        let mut new_sync_locks = 0u64;
        let mut new_header_errors = 0u64;

        loop {
            match self.state {
                RxState::Searching { mut pending_lock } => {
                    if let Some((best_pos, _)) = pending_lock {
                        if self.read_pos >= best_pos + n / 2 {
                            self.read_pos = best_pos + n;
                            self.state = RxState::ReceivingHeader {
                                bits: Vec::with_capacity(HEADER_LEN * 8),
                                drift_cooldown: 0,
                            };
                            self.reset_slots();
                            new_sync_locks += 1;
                            continue;
                        }
                    }

                    if self.read_pos + n > self.disc_buf.len() {
                        break;
                    }

                    let (bit, eye, env, _pt) = self.evaluate_symbol(self.read_pos);
                    if env < self.squelch_env {
                        self.carrier_detect = false;
                        if pending_lock.is_none() {
                            self.reset_slots();
                            let skip = ((n / 2) / self.search_step).max(1) * self.search_step;
                            self.read_pos += skip;
                        } else {
                            self.read_pos += self.search_step;
                        }
                        continue;
                    }

                    self.carrier_detect = true;
                    let slot_idx = (self.read_pos / self.search_step) % self.slots.len();
                    let slot = &mut self.slots[slot_idx];
                    slot.shift_reg = (slot.shift_reg << 1) | (bit as u32);
                    slot.eye_ema = slot.eye_ema * 0.75 + eye * 0.25;
                    slot.bits_seen = slot.bits_seen.saturating_add(1);

                    let hamming = (slot.shift_reg ^ SYNC_WORD).count_ones();
                    if slot.bits_seen >= 32 && hamming <= 1 {
                        let score = slot.eye_ema - (hamming as f32) * 0.35;
                        match pending_lock {
                            Some((ref mut best_pos, ref mut best_score)) => {
                                if score > *best_score {
                                    *best_pos = self.read_pos;
                                    *best_score = score;
                                }
                            }
                            None => {
                                pending_lock = Some((self.read_pos, score));
                            }
                        }
                        self.state = RxState::Searching { pending_lock };
                    }

                    self.read_pos += self.search_step;
                }

                RxState::ReceivingHeader { .. } => {
                    if self.read_pos + n + 1 > self.disc_buf.len() {
                        break;
                    }
                    let (bit, eye, env, pt) = self.evaluate_symbol(self.read_pos);
                    self.carrier_detect = env >= self.squelch_env * 0.5;
                    constellation_points.push(pt);
                    let nudge = self.compute_timing_nudge(eye);

                    let done = if let RxState::ReceivingHeader {
                        bits,
                        drift_cooldown,
                    } = &mut self.state
                    {
                        bits.push(bit);
                        if *drift_cooldown == 0 && nudge != 0 {
                            self.read_pos = (self.read_pos as isize + nudge) as usize;
                            *drift_cooldown = 4;
                        } else if *drift_cooldown > 0 {
                            *drift_cooldown -= 1;
                        }
                        bits.len() >= HEADER_LEN * 8
                    } else {
                        false
                    };

                    self.read_pos += n;

                    if done {
                        let hdr_bytes = if let RxState::ReceivingHeader { bits, .. } = &self.state {
                            bits_to_bytes(bits)
                        } else {
                            Vec::new()
                        };
                        let hdr_arr: [u8; HEADER_LEN] = hdr_bytes[..HEADER_LEN].try_into().unwrap();
                        if let Some(header) = parse_header(&hdr_arr) {
                            let total_bytes = header.payload_len + CRC32_LEN;
                            self.state = RxState::ReceivingPayload {
                                header,
                                total_bytes,
                                bits: Vec::with_capacity(total_bytes * 8),
                                drift_cooldown: 0,
                            };
                        } else {
                            new_header_errors += 1;
                            self.state = RxState::Searching { pending_lock: None };
                            self.reset_slots();
                        }
                    }
                }

                RxState::ReceivingPayload { .. } => {
                    if self.read_pos + n + 1 > self.disc_buf.len() {
                        break;
                    }
                    let (bit, eye, env, pt) = self.evaluate_symbol(self.read_pos);
                    self.carrier_detect = env >= self.squelch_env * 0.5;
                    constellation_points.push(pt);
                    let nudge = self.compute_timing_nudge(eye);

                    let done = if let RxState::ReceivingPayload {
                        total_bytes,
                        bits,
                        drift_cooldown,
                        ..
                    } = &mut self.state
                    {
                        bits.push(bit);
                        if *drift_cooldown == 0 && nudge != 0 {
                            self.read_pos = (self.read_pos as isize + nudge) as usize;
                            *drift_cooldown = 4;
                        } else if *drift_cooldown > 0 {
                            *drift_cooldown -= 1;
                        }
                        bits.len() >= *total_bytes * 8
                    } else {
                        false
                    };

                    self.read_pos += n;

                    if done {
                        if let RxState::ReceivingPayload { header, bits, .. } =
                            std::mem::replace(&mut self.state, RxState::Searching { pending_lock: None })
                        {
                            let body = bits_to_bytes(&bits);
                            let (payload, crc_ok) = decode_body(header, &body, ScramblerKind::Lfsr9);
                            let total_bits =
                                PREAMBLE_BITS + 32 + (HEADER_LEN + header.payload_len + CRC32_LEN) * 8;
                            let airtime_ms =
                                (total_bits as f32 / self.profile.preset.bitrate_bps() as f32) * 1000.0;
                            frames.push(DecodedFrame {
                                flags: header.flags,
                                payload,
                                crc_ok,
                                airtime_ms,
                            });
                            self.reset_slots();
                        }
                    }
                }
            }
        }

        // Compact consumed discriminator/envelope samples while keeping slot alignment intact.
        if self.read_pos > 4096 {
            let align = self.search_step * self.slots.len();
            let drop_count = (self.read_pos.saturating_sub(2) / align) * align;
            if drop_count > 0 {
                self.disc_buf.drain(0..drop_count);
                self.env_buf.drain(0..drop_count);
                self.read_pos -= drop_count;
                if let RxState::Searching {
                    pending_lock: Some((ref mut best_pos, _)),
                } = self.state
                {
                    *best_pos = best_pos.saturating_sub(drop_count);
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::framing::FLAG_IPV4;
    use crate::dsp::rrc::PstnLineFilter;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    fn add_awgn(samples: &mut [f32], snr_db: f32, seed: u64) {
        let sig_pow: f32 = samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32;
        let sigma = (sig_pow / 10.0f32.powf(snr_db / 10.0)).sqrt();
        let mut rng = StdRng::seed_from_u64(seed);
        for s in samples.iter_mut() {
            let u1 = rng.gen::<f32>().clamp(1e-7, 1.0);
            let u2 = rng.gen::<f32>();
            let z = (-2.0 * u1.ln()).sqrt() * (std::f32::consts::TAU * u2).cos();
            *s += z * sigma;
        }
    }

    #[test]
    fn bell103_v21_bell202_roundtrip_and_pstn_filter() {
        let payload: Vec<u8> = (0u8..64).collect();
        for preset in [ModemPreset::Bell103, ModemPreset::V21, ModemPreset::Bell202] {
            for high in [false, true] {
                if preset == ModemPreset::Bell202 && high {
                    continue;
                }
                let profile = FskProfile::for_standard(preset, high);
                let mut tx = FskModulator::new(profile.clone());
                let mut rx = FskDemodulator::new(profile);
                let mut pstn = PstnLineFilter::new(SAMPLE_RATE);

                let mut audio = vec![0.0f32; 53];
                audio.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload));
                audio.extend(std::iter::repeat_n(0.0f32, 600));
                for s in &mut audio {
                    *s = pstn.process(*s);
                }

                let mut decoded = Vec::new();
                for chunk in audio.chunks(256) {
                    decoded.extend(rx.process_samples(chunk).frames);
                }
                assert_eq!(decoded.len(), 1, "{:?} high={} failed", preset, high);
                assert!(decoded[0].crc_ok);
                assert_eq!(decoded[0].payload, payload);
            }
        }
    }

    #[test]
    fn bell103_and_v21_simultaneous_mono_fdd_separation() {
        for preset in [ModemPreset::Bell103, ModemPreset::V21] {
            let payload_a = b"Originate -> Answer simultaneous FDD!".to_vec();
            let payload_b = b"Answer -> Originate simultaneous FDD!".to_vec();

            let mut tx_a = FskModulator::new(FskProfile::for_standard(preset, false));
            let mut rx_b = FskDemodulator::new(FskProfile::for_standard(preset, false));
            let mut tx_b = FskModulator::new(FskProfile::for_standard(preset, true));
            let mut rx_a = FskDemodulator::new(FskProfile::for_standard(preset, true));

            let sig_a = tx_a.modulate_frame(FLAG_IPV4, &payload_a);
            let sig_b = tx_b.modulate_frame(FLAG_IPV4, &payload_b);

            let len = sig_a.len().max(sig_b.len()) + 800;
            let mut mono = vec![0.0f32; len];
            for i in 0..sig_a.len() {
                mono[71 + i] += sig_a[i] * 0.5;
            }
            for i in 0..sig_b.len() {
                mono[97 + i] += sig_b[i] * 0.5;
            }
            add_awgn(&mut mono, 18.0, 103);

            let out_a = rx_a.process_samples(&mono);
            let out_b = rx_b.process_samples(&mono);
            assert_eq!(out_a.frames.len(), 1, "{:?} A rx failed", preset);
            assert!(out_a.frames[0].crc_ok);
            assert_eq!(out_a.frames[0].payload, payload_b);
            assert_eq!(out_b.frames.len(), 1, "{:?} B rx failed", preset);
            assert!(out_b.frames[0].crc_ok);
            assert_eq!(out_b.frames[0].payload, payload_a);
        }
    }

    #[test]
    fn bell202_14db_snr_and_100ppm_clock_drift() {
        let payload: Vec<u8> = (0..256).map(|i| (i * 29) as u8).collect();
        let profile = FskProfile::for_standard(ModemPreset::Bell202, false);
        let mut tx = FskModulator::new(profile.clone());
        let mut rx = FskDemodulator::new(profile);

        let raw = tx.modulate_frame(FLAG_IPV4, &payload);
        let ratio = 1.0001_f64;
        let drifted_len = ((raw.len() as f64) / ratio) as usize;
        let mut drifted = vec![0.0f32; 33];
        for i in 0..drifted_len {
            let src = i as f64 * ratio;
            let idx = src as usize;
            let frac = (src - idx as f64) as f32;
            let s0 = raw[idx.min(raw.len() - 1)];
            let s1 = raw[(idx + 1).min(raw.len() - 1)];
            drifted.push(s0 + (s1 - s0) * frac);
        }
        drifted.extend(std::iter::repeat_n(0.0f32, 400));
        add_awgn(&mut drifted, 14.0, 202);

        let out = rx.process_samples(&drifted);
        assert_eq!(out.frames.len(), 1);
        assert!(out.frames[0].crc_ok);
        assert_eq!(out.frames[0].payload, payload);
    }
}
