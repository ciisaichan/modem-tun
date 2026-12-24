//! Continuous-Phase FSK (CPFSK) modulator and non-coherent quadrature matched-filter
//! demodulator with preamble timing recovery, early-late tracking, and 2D constellation
//! signal-space projection.

use std::f64::consts::TAU;

use crate::config::{DuplexMode, ModemPreset, NodeRole};
use crate::dsp::framing::{decode_body, encode_frame, parse_header, FrameHeader, CRC32_LEN, HEADER_LEN};
use crate::dsp::{SAMPLE_RATE, SYNC_WORD};
use crate::telemetry::ConstellationPoint;

/// Number of alternating symbols in the burst preamble used for carrier & timing lock.
const PREAMBLE_SYMBOLS: usize = 32;

/// Number of ramp-in/ramp-out guard symbols bracketing each burst.
const GUARD_SYMBOLS: usize = 2;

/// Physical-layer frequency & timing profile for one TX or RX direction.
#[derive(Clone, Debug)]
pub struct FskProfile {
    pub preset: ModemPreset,
    pub sample_rate: u32,
    pub samples_per_symbol: usize,
    pub bits_per_symbol: usize,
    /// Orthogonal tone frequencies in Hz (length 2 for BFSK, length 4 for 4-FSK).
    pub tones_hz: Vec<f32>,
    /// Unused orthogonal DFT frequency in Hz used as the quadrature noise axis for BFSK constellation.
    pub noise_ref_hz: f32,
}

impl FskProfile {
    /// Build a profile for a given preset, duplex mode, and transmission band.
    ///
    /// In `StereoSplit` mode both directions share the clean lower band because they live on
    /// separate stereo channels (Ch 0 vs Ch 1). In `FddMono` mode the Answerer shifts to an
    /// orthogonal higher frequency band so both directions coexist on one mono channel.
    pub fn for_band(preset: ModemPreset, duplex: DuplexMode, use_high_band: bool) -> Self {
        let samples_per_symbol = (SAMPLE_RATE / preset.baud_rate()) as usize;
        let bits_per_symbol = preset.bits_per_symbol();
        let high = duplex == DuplexMode::FddMono && use_high_band && preset.supports_fdd_mono();

        let (tones_hz, noise_ref_hz) = match (preset, high) {
            (ModemPreset::Retro300, false) => (vec![1200.0, 2100.0], 1500.0),
            (ModemPreset::Retro300, true) => (vec![3300.0, 4200.0], 3600.0),

            (ModemPreset::Classic1200, false) => (vec![1200.0, 2400.0], 6000.0),
            (ModemPreset::Classic1200, true) => (vec![3600.0, 4800.0], 7200.0),

            (ModemPreset::Fast2400, false) => (vec![2400.0, 4800.0], 12000.0),
            (ModemPreset::Fast2400, true) => (vec![7200.0, 9600.0], 14400.0),

            (ModemPreset::Turbo4800, false) => (vec![2400.0, 4800.0, 7200.0, 9600.0], 12000.0),
            (ModemPreset::Turbo4800, true) => (vec![12000.0, 14400.0, 16800.0, 19200.0], 21600.0),

            (ModemPreset::Hyper9600, _) => (vec![4800.0, 9600.0, 14400.0, 19200.0], 2400.0),
        };

        Self {
            preset,
            sample_rate: SAMPLE_RATE,
            samples_per_symbol,
            bits_per_symbol,
            tones_hz,
            noise_ref_hz,
        }
    }

    /// Return the TX and RX profiles for a node role.
    pub fn tx_rx_for_role(preset: ModemPreset, duplex: DuplexMode, role: NodeRole) -> (Self, Self) {
        match role {
            NodeRole::Caller => (
                Self::for_band(preset, duplex, false),
                Self::for_band(preset, duplex, true),
            ),
            NodeRole::Answerer => (
                Self::for_band(preset, duplex, true),
                Self::for_band(preset, duplex, false),
            ),
        }
    }

    /// Ideal constellation targets `[(x, y, label)]` for rendering crosshairs in Dear ImGui.
    pub fn ideal_constellation_targets(&self) -> Vec<(f32, f32, &'static str)> {
        if self.bits_per_symbol == 1 {
            vec![(-0.75, 0.0, "0"), (0.75, 0.0, "1")]
        } else {
            vec![
                (-0.70, -0.70, "00"),
                (0.70, -0.70, "01"),
                (0.70, 0.70, "11"),
                (-0.70, 0.70, "10"),
            ]
        }
    }
}

/// Map 2 raw bits (`0..=3`) to Gray-coded 4-FSK symbol index.
#[inline]
fn bits_to_symbol(bits: u8, bits_per_symbol: usize) -> usize {
    if bits_per_symbol == 1 {
        (bits & 1) as usize
    } else {
        match bits & 0b11 {
            0b00 => 0,
            0b01 => 1,
            0b11 => 2,
            0b10 => 3,
            _ => unreachable!(),
        }
    }
}

/// Map a Gray-coded symbol index back to raw bits.
#[inline]
fn symbol_to_bits(sym: usize, bits_per_symbol: usize) -> u8 {
    if bits_per_symbol == 1 {
        (sym & 1) as u8
    } else {
        match sym & 0b11 {
            0 => 0b00,
            1 => 0b01,
            2 => 0b11,
            3 => 0b10,
            _ => 0,
        }
    }
}

/// Continuous-phase FSK burst modulator.
pub struct CpfskModulator {
    profile: FskProfile,
    phase: f64,
    amplitude: f32,
}

impl CpfskModulator {
    pub fn new(profile: FskProfile) -> Self {
        Self {
            profile,
            phase: 0.0,
            amplitude: 0.72,
        }
    }

    /// Modulate a complete framed packet into 48 kHz mono `f32` PCM samples.
    pub fn modulate_frame(&mut self, flags: u8, payload: &[u8]) -> Vec<f32> {
        let frame_bytes = encode_frame(flags, payload);
        let bps = self.profile.bits_per_symbol;
        let max_sym = self.profile.tones_hz.len() - 1;

        let sync_symbols = 32 / bps;
        let data_symbols = (frame_bytes.len() * 8) / bps;
        let total_symbols = GUARD_SYMBOLS + PREAMBLE_SYMBOLS + sync_symbols + data_symbols + GUARD_SYMBOLS;

        let mut symbols = Vec::with_capacity(total_symbols);

        // Leading guard symbols (ramped up smoothly before preamble starts).
        for _ in 0..GUARD_SYMBOLS {
            symbols.push(0);
        }

        // Alternating preamble symbols (`0, M-1, 0, M-1, ...`) for sharp timing lock.
        for i in 0..PREAMBLE_SYMBOLS {
            symbols.push(if i % 2 == 0 { 0 } else { max_sym });
        }

        // 32-bit sync word (MSB-first).
        for bit_idx in (0..32).step_by(bps) {
            let shift = 32 - bps - bit_idx;
            let mask = (1u32 << bps) - 1;
            let bits = ((SYNC_WORD >> shift) & mask) as u8;
            symbols.push(bits_to_symbol(bits, bps));
        }

        // Framed bytes (MSB-first).
        for &byte in &frame_bytes {
            for bit_idx in (0..8).step_by(bps) {
                let shift = 8 - bps - bit_idx;
                let mask = (1u8 << bps) - 1;
                let bits = (byte >> shift) & mask;
                symbols.push(bits_to_symbol(bits, bps));
            }
        }

        // Trailing guard symbols (ramped down smoothly to silence).
        for _ in 0..GUARD_SYMBOLS {
            symbols.push(0);
        }

        let n = self.profile.samples_per_symbol;
        let mut out = Vec::with_capacity(symbols.len() * n);
        let sr = self.profile.sample_rate as f64;

        for &sym in &symbols {
            let freq = self.profile.tones_hz[sym] as f64;
            let dphi = TAU * freq / sr;
            for _ in 0..n {
                out.push((self.phase.sin() as f32) * self.amplitude);
                self.phase += dphi;
                if self.phase >= TAU {
                    self.phase -= TAU;
                }
            }
        }

        // Apply raised-cosine fade-in/fade-out strictly inside the guard symbols so the
        // preamble and data symbols stay at full nominal amplitude.
        let ramp = (GUARD_SYMBOLS * n).min(out.len() / 2);
        for i in 0..ramp {
            let w = 0.5 * (1.0 - (std::f32::consts::PI * i as f32 / ramp as f32).cos());
            out[i] *= w;
            let tail_idx = out.len() - 1 - i;
            out[tail_idx] *= w;
        }

        out
    }
}

/// Output emitted by [`CpfskDemodulator::process_samples`].
#[derive(Debug)]
pub struct DemodOutput {
    pub frames: Vec<DecodedFrame>,
    pub constellation_points: Vec<ConstellationPoint>,
    pub carrier_detect: bool,
    pub new_sync_locks: u64,
    pub new_header_errors: u64,
}

/// One demodulated data-link frame.
#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub flags: u8,
    pub payload: Vec<u8>,
    pub crc_ok: bool,
    pub airtime_ms: f32,
}

#[derive(Clone, Default)]
struct SyncSlot {
    shift_reg: u32,
    /// Smoothed symbol decision margin used to choose the exact center of the eye diagram.
    margin_ema: f32,
    /// Number of symbols seen since squelch wake.
    symbols_seen: u32,
}

enum RxState {
    Searching {
        /// Pending best sync match waiting up to `N/2` samples to peak-pick eye center.
        pending_lock: Option<(usize, f32)>,
    },
    ReceivingHeader {
        bits: Vec<u8>,
        symbols_received: usize,
        drift_cooldown: usize,
    },
    ReceivingPayload {
        header: FrameHeader,
        total_bytes: usize,
        bits: Vec<u8>,
        symbols_received: usize,
        drift_cooldown: usize,
    },
}

/// Non-coherent quadrature matched-filter CPFSK demodulator.
pub struct CpfskDemodulator {
    profile: FskProfile,
    /// Precomputed `cos` and `sin` correlation tables per tone (`[tone][sample_idx]`).
    cos_tabs: Vec<Vec<f32>>,
    sin_tabs: Vec<Vec<f32>>,
    /// Precomputed orthogonal noise-axis reference tables for BFSK constellation Y-axis.
    noise_cos: Vec<f32>,
    noise_sin: Vec<f32>,
    /// Sliding sample buffer and current read cursor.
    buf: Vec<f32>,
    read_pos: usize,
    /// Sample stride during search (`1` for `N <= 40`, `2` for `N = 160` for fast CPU).
    search_step: usize,
    /// Per-phase sync shift registers indexed by `(pos / search_step) % num_slots`.
    slots: Vec<SyncSlot>,
    state: RxState,
    carrier_detect: bool,
    /// Squelch energy threshold on matched-filter magnitude squared.
    squelch_energy: f32,
}

impl CpfskDemodulator {
    pub fn new(profile: FskProfile) -> Self {
        let n = profile.samples_per_symbol;
        let sr = profile.sample_rate as f64;
        let scale = 2.0 / n as f32;

        let mut cos_tabs = Vec::with_capacity(profile.tones_hz.len());
        let mut sin_tabs = Vec::with_capacity(profile.tones_hz.len());

        for &freq in &profile.tones_hz {
            let mut ct = Vec::with_capacity(n);
            let mut st = Vec::with_capacity(n);
            for i in 0..n {
                let ang = TAU * (freq as f64) * (i as f64) / sr;
                ct.push(ang.cos() as f32 * scale);
                st.push(ang.sin() as f32 * scale);
            }
            cos_tabs.push(ct);
            sin_tabs.push(st);
        }

        let mut noise_cos = Vec::with_capacity(n);
        let mut noise_sin = Vec::with_capacity(n);
        for i in 0..n {
            let ang = TAU * (profile.noise_ref_hz as f64) * (i as f64) / sr;
            noise_cos.push(ang.cos() as f32 * scale);
            noise_sin.push(ang.sin() as f32 * scale);
        }

        let search_step = if n >= 120 { 2 } else { 1 };
        let num_slots = n / search_step;

        Self {
            profile,
            cos_tabs,
            sin_tabs,
            noise_cos,
            noise_sin,
            buf: Vec::with_capacity(8192),
            read_pos: 0,
            search_step,
            slots: vec![SyncSlot::default(); num_slots],
            state: RxState::Searching { pending_lock: None },
            carrier_detect: false,
            squelch_energy: 0.0025, // Corresponds to ~0.05 peak amplitude (~-26 dBFS).
        }
    }

    /// Evaluate the non-coherent matched filter bank over `window` (length `N`).
    ///
    /// Returns `(best_symbol, margin, total_energy, constellation_point)`.
    #[inline]
    fn evaluate_symbol(&self, window: &[f32]) -> (usize, f32, f32, ConstellationPoint) {
        let num_tones = self.cos_tabs.len();
        let mut amps = [0.0f32; 4];
        let mut total_energy = 0.0f32;

        for t in 0..num_tones {
            let ct = &self.cos_tabs[t];
            let st = &self.sin_tabs[t];
            let mut i_acc = 0.0f32;
            let mut q_acc = 0.0f32;
            for k in 0..window.len() {
                let s = window[k];
                i_acc += s * ct[k];
                q_acc += s * st[k];
            }
            let e = i_acc * i_acc + q_acc * q_acc;
            total_energy += e;
            amps[t] = e.sqrt();
        }

        let mut best_idx = 0usize;
        let mut best_amp = amps[0];
        let mut second_amp = 0.0f32;
        for (idx, &a) in amps.iter().enumerate().take(num_tones).skip(1) {
            if a > best_amp {
                second_amp = best_amp;
                best_amp = a;
                best_idx = idx;
            } else if a > second_amp {
                second_amp = a;
            }
        }

        let margin = (best_amp - second_amp) / (best_amp + 1e-6);
        let constellation = self.project_constellation(window, &amps[..num_tones], best_idx);
        (best_idx, margin, total_energy, constellation)
    }

    /// Project matched-filter outputs onto a normalized 2D constellation diagram and compute EVM.
    #[inline]
    fn project_constellation(&self, window: &[f32], amps: &[f32], best_idx: usize) -> ConstellationPoint {
        if self.profile.bits_per_symbol == 1 {
            // BFSK: X-axis is bipolar tone difference, Y-axis is signed orthogonal noise-bin projection.
            let mut n_i = 0.0f32;
            let mut n_q = 0.0f32;
            for k in 0..window.len() {
                let s = window[k];
                n_i += s * self.noise_cos[k];
                n_q += s * self.noise_sin[k];
            }
            let n_amp = (n_i * n_i + n_q * n_q).sqrt();
            let norm = (amps[0] * amps[0] + amps[1] * amps[1] + n_amp * n_amp).sqrt().max(1e-6);
            let x = 0.75 * (amps[1] - amps[0]) / norm;
            let y = 0.75 * (n_i / norm);
            let target_x = if best_idx == 0 { -0.75 } else { 0.75 };
            let evm = ((x - target_x).hypot(y)) / 0.75;
            ConstellationPoint {
                x: x.clamp(-1.15, 1.15),
                y: y.clamp(-1.15, 1.15),
                symbol: best_idx as u8,
                evm,
            }
        } else {
            // 4-FSK: Project 4 orthogonal tone magnitudes onto the 4 QPSK-style quadrants matching Gray codes.
            let norm = (amps[0] * amps[0]
                + amps[1] * amps[1]
                + amps[2] * amps[2]
                + amps[3] * amps[3])
                .sqrt()
                .max(1e-6);
            let x = 0.70 * ((amps[1] + amps[2]) - (amps[0] + amps[3])) / norm;
            let y = 0.70 * ((amps[2] + amps[3]) - (amps[0] + amps[1])) / norm;
            let (tx, ty) = match best_idx {
                0 => (-0.70, -0.70),
                1 => (0.70, -0.70),
                2 => (0.70, 0.70),
                _ => (-0.70, 0.70),
            };
            let evm = (x - tx).hypot(y - ty) / (0.70_f32.hypot(0.70));
            ConstellationPoint {
                x: x.clamp(-1.15, 1.15),
                y: y.clamp(-1.15, 1.15),
                symbol: best_idx as u8,
                evm,
            }
        }
    }

    fn reset_slots(&mut self) {
        for s in &mut self.slots {
            s.shift_reg = 0;
            s.margin_ema = 0.0;
            s.symbols_seen = 0;
        }
    }

    /// Feed a chunk of incoming 48 kHz mono audio samples into the demodulator.
    pub fn process_samples(&mut self, samples: &[f32]) -> DemodOutput {
        self.buf.extend_from_slice(samples);

        let n = self.profile.samples_per_symbol;
        let bps = self.profile.bits_per_symbol;
        let mut frames = Vec::new();
        let mut constellation_points = Vec::new();
        let mut new_sync_locks = 0u64;
        let mut new_header_errors = 0u64;

        loop {
            match self.state {
                RxState::Searching { mut pending_lock } => {
                    // Check if a pending sync lock has finished its N/2 peak-picking window.
                    if let Some((best_pos, _best_score)) = pending_lock {
                        if self.read_pos >= best_pos + n / 2 {
                            // Jump cleanly to the first symbol right after the best-aligned sync word.
                            let next_sym_pos = best_pos + n;
                            self.read_pos = next_sym_pos;
                            self.state = RxState::ReceivingHeader {
                                bits: Vec::with_capacity(HEADER_LEN * 8),
                                symbols_received: 0,
                                drift_cooldown: 0,
                            };
                            self.reset_slots();
                            new_sync_locks += 1;
                            continue;
                        }
                    }

                    if self.read_pos + n > self.buf.len() {
                        break;
                    }

                    let (sym, margin, energy, _pt) = {
                        let window = &self.buf[self.read_pos..self.read_pos + n];
                        self.evaluate_symbol(window)
                    };

                    if energy < self.squelch_energy {
                        self.carrier_detect = false;
                        if pending_lock.is_none() {
                            self.reset_slots();
                            // Fast-forward through silence without evaluating every sample.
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
                    let raw_bits = symbol_to_bits(sym, bps) as u32;
                    slot.shift_reg = (slot.shift_reg << bps) | raw_bits;
                    slot.margin_ema = slot.margin_ema * 0.75 + margin * 0.25;
                    slot.symbols_seen = slot.symbols_seen.saturating_add(1);

                    // Require exact or 1-bit-tolerant sync word match after observing some preamble.
                    let hamming = (slot.shift_reg ^ SYNC_WORD).count_ones();
                    let min_syms = 32 / bps;
                    if slot.symbols_seen >= min_syms as u32 && hamming <= 1 {
                        let score = slot.margin_ema - (hamming as f32) * 0.25;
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
                    // Need 1 extra trailing sample for early-late timing check.
                    if self.read_pos + n + 1 > self.buf.len() {
                        break;
                    }
                    let window = &self.buf[self.read_pos..self.read_pos + n];
                    let (sym, margin, energy, pt) = self.evaluate_symbol(window);
                    self.carrier_detect = energy >= self.squelch_energy * 0.5;
                    constellation_points.push(pt);

                    let nudge = self.compute_timing_nudge(margin);

                    let bits_val = symbol_to_bits(sym, bps);
                    let done_header = if let RxState::ReceivingHeader {
                        bits,
                        symbols_received,
                        drift_cooldown,
                    } = &mut self.state
                    {
                        for b in (0..bps).rev() {
                            bits.push((bits_val >> b) & 1);
                        }
                        *symbols_received += 1;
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

                    if done_header {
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
                                symbols_received: 0,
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
                    if self.read_pos + n + 1 > self.buf.len() {
                        break;
                    }
                    let window = &self.buf[self.read_pos..self.read_pos + n];
                    let (sym, margin, energy, pt) = self.evaluate_symbol(window);
                    self.carrier_detect = energy >= self.squelch_energy * 0.5;
                    constellation_points.push(pt);

                    let nudge = self.compute_timing_nudge(margin);
                    let bits_val = symbol_to_bits(sym, bps);

                    let finished = if let RxState::ReceivingPayload {
                        total_bytes,
                        bits,
                        symbols_received,
                        drift_cooldown,
                        ..
                    } = &mut self.state
                    {
                        for b in (0..bps).rev() {
                            bits.push((bits_val >> b) & 1);
                        }
                        *symbols_received += 1;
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

                    if finished {
                        if let RxState::ReceivingPayload { header, bits, .. } =
                            std::mem::replace(&mut self.state, RxState::Searching { pending_lock: None })
                        {
                            let body_bytes = bits_to_bytes(&bits);
                            let (payload, crc_ok) = decode_body(header, &body_bytes);
                            let total_bits =
                                (PREAMBLE_SYMBOLS * bps) + 32 + (HEADER_LEN + header.payload_len + CRC32_LEN) * 8;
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

        // Periodically compact consumed samples from the front of the buffer.
        if self.read_pos > 4096 {
            let drop_count = self.read_pos.saturating_sub(2);
            // Keep read_pos aligned to search_step so slot indices remain continuous if searching.
            let aligned_drop = (drop_count / (self.search_step * self.slots.len()))
                * (self.search_step * self.slots.len());
            if aligned_drop > 0 {
                self.buf.drain(0..aligned_drop);
                self.read_pos -= aligned_drop;
                if let RxState::Searching {
                    pending_lock: Some((ref mut best_pos, _)),
                } = self.state
                {
                    *best_pos = best_pos.saturating_sub(aligned_drop);
                }
            }
        }

        DemodOutput {
            frames,
            constellation_points,
            carrier_detect: self.carrier_detect,
            new_sync_locks,
            new_header_errors,
        }
    }

    /// Lightweight early-late gate (±1 sample) to track minor soundcard clock drift.
    #[inline]
    fn compute_timing_nudge(&self, center_margin: f32) -> isize {
        let n = self.profile.samples_per_symbol;
        if self.read_pos == 0 || self.read_pos + n + 1 >= self.buf.len() {
            return 0;
        }
        let early_margin = self.evaluate_margin_only(&self.buf[self.read_pos - 1..self.read_pos - 1 + n]);
        let late_margin = self.evaluate_margin_only(&self.buf[self.read_pos + 1..self.read_pos + 1 + n]);

        if late_margin > center_margin * 1.12 && late_margin > early_margin {
            1
        } else if early_margin > center_margin * 1.12 && early_margin > late_margin {
            -1
        } else {
            0
        }
    }

    #[inline]
    fn evaluate_margin_only(&self, window: &[f32]) -> f32 {
        let num_tones = self.cos_tabs.len();
        let mut best_amp = 0.0f32;
        let mut second_amp = 0.0f32;
        for t in 0..num_tones {
            let ct = &self.cos_tabs[t];
            let st = &self.sin_tabs[t];
            let mut i_acc = 0.0f32;
            let mut q_acc = 0.0f32;
            for k in 0..window.len() {
                let s = window[k];
                i_acc += s * ct[k];
                q_acc += s * st[k];
            }
            let a = (i_acc * i_acc + q_acc * q_acc).sqrt();
            if a > best_amp {
                second_amp = best_amp;
                best_amp = a;
            } else if a > second_amp {
                second_amp = a;
            }
        }
        (best_amp - second_amp) / (best_amp + 1e-6)
    }
}

fn bits_to_bytes(bits: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bits.len() / 8);
    for chunk in bits.chunks_exact(8) {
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
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    fn add_awgn(samples: &mut [f32], snr_db: f32, seed: u64) {
        let sig_pow: f32 = samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32;
        let noise_pow = sig_pow / 10.0f32.powf(snr_db / 10.0);
        let sigma = noise_pow.sqrt();
        let mut rng = StdRng::seed_from_u64(seed);
        for s in samples.iter_mut() {
            // Box-Muller Gaussian noise.
            let u1: f32 = rng.gen::<f32>().clamp(1e-7, 1.0);
            let u2: f32 = rng.gen::<f32>();
            let z = (-2.0 * u1.ln()).sqrt() * (std::f32::consts::TAU * u2).cos();
            *s += z * sigma;
        }
    }

    #[test]
    fn all_presets_roundtrip_with_arbitrary_offset() {
        let payload: Vec<u8> = (0u8..84).collect();
        for preset in ModemPreset::ALL {
            let profile = FskProfile::for_band(preset, DuplexMode::StereoSplit, false);
            let mut modulator = CpfskModulator::new(profile.clone());
            let mut demod = CpfskDemodulator::new(profile.clone());

            // Prepend arbitrary non-aligned leading silence to verify symbol timing lock.
            let mut audio = vec![0.0f32; 37];
            audio.extend_from_slice(&modulator.modulate_frame(FLAG_IPV4, &payload));
            audio.extend(std::iter::repeat(0.0f32).take(400));

            let mut decoded = Vec::new();
            let mut pts = Vec::new();
            for chunk in audio.chunks(256) {
                let out = demod.process_samples(chunk);
                decoded.extend(out.frames);
                pts.extend(out.constellation_points);
            }

            assert_eq!(decoded.len(), 1, "preset {:?} failed to decode", preset);
            assert!(decoded[0].crc_ok, "preset {:?} CRC failed", preset);
            assert_eq!(decoded[0].payload, payload);
            assert!(!pts.is_empty());
            let avg_evm: f32 = pts.iter().map(|p| p.evm).sum::<f32>() / pts.len() as f32;
            assert!(
                avg_evm < 0.08,
                "preset {:?} clean EVM too high: {:.4}",
                preset,
                avg_evm
            );
        }
    }

    #[test]
    fn noisy_channel_14db_snr_roundtrip() {
        let payload = vec![0xAA; 128];
        let profile = FskProfile::for_band(ModemPreset::Turbo4800, DuplexMode::StereoSplit, false);
        let mut modulator = CpfskModulator::new(profile.clone());
        let mut demod = CpfskDemodulator::new(profile);

        let mut audio = vec![0.0f32; 73];
        audio.extend_from_slice(&modulator.modulate_frame(FLAG_IPV4, &payload));
        audio.extend(std::iter::repeat(0.0f32).take(300));
        add_awgn(&mut audio, 14.0, 42);

        let out = demod.process_samples(&audio);
        assert_eq!(out.frames.len(), 1);
        assert!(out.frames[0].crc_ok);
        assert_eq!(out.frames[0].payload, payload);
    }

    #[test]
    fn fdd_mono_simultaneous_bidirectional_separation() {
        let payload_a = b"Caller -> Answerer simultaneous FDD payload!".to_vec();
        let payload_b = b"Answerer -> Caller simultaneous FDD reply!!".to_vec();

        let (tx_a_prof, rx_a_prof) =
            FskProfile::tx_rx_for_role(ModemPreset::Turbo4800, DuplexMode::FddMono, NodeRole::Caller);
        let (tx_b_prof, rx_b_prof) =
            FskProfile::tx_rx_for_role(ModemPreset::Turbo4800, DuplexMode::FddMono, NodeRole::Answerer);

        let mut mod_a = CpfskModulator::new(tx_a_prof);
        let mut mod_b = CpfskModulator::new(tx_b_prof);
        let mut demod_a = CpfskDemodulator::new(rx_a_prof);
        let mut demod_b = CpfskDemodulator::new(rx_b_prof);

        let sig_a = mod_a.modulate_frame(FLAG_IPV4, &payload_a);
        let sig_b = mod_b.modulate_frame(FLAG_IPV4, &payload_b);

        // Sum both transmissions onto a single shared mono channel at the exact same time!
        let len = sig_a.len().max(sig_b.len()) + 400;
        let mut mono = vec![0.0f32; len];
        for i in 0..sig_a.len() {
            mono[50 + i] += sig_a[i] * 0.5;
        }
        for i in 0..sig_b.len() {
            mono[63 + i] += sig_b[i] * 0.5;
        }

        let out_a = demod_a.process_samples(&mono);
        let out_b = demod_b.process_samples(&mono);

        assert_eq!(out_a.frames.len(), 1);
        assert!(out_a.frames[0].crc_ok);
        assert_eq!(out_a.frames[0].payload, payload_b);

        assert_eq!(out_b.frames.len(), 1);
        assert!(out_b.frames[0].crc_ok);
        assert_eq!(out_b.frames[0].payload, payload_a);
    }

    #[test]
    fn clock_drift_100ppm_tracking_over_mtu_frame() {
        let payload: Vec<u8> = (0..576).map(|i| (i * 37) as u8).collect();
        let profile = FskProfile::for_band(ModemPreset::Turbo4800, DuplexMode::StereoSplit, false);
        let mut modulator = CpfskModulator::new(profile.clone());
        let mut demod = CpfskDemodulator::new(profile);

        let raw = modulator.modulate_frame(FLAG_IPV4, &payload);
        // Resample by +100 ppm (linear interpolation) to simulate two independent sound cards.
        let ratio = 1.0001_f64;
        let drifted_len = ((raw.len() as f64) / ratio) as usize;
        let mut drifted = vec![0.0f32; 25];
        for i in 0..drifted_len {
            let src = i as f64 * ratio;
            let idx = src as usize;
            let frac = (src - idx as f64) as f32;
            let s0 = raw[idx.min(raw.len() - 1)];
            let s1 = raw[(idx + 1).min(raw.len() - 1)];
            drifted.push(s0 + (s1 - s0) * frac);
        }
        drifted.extend(std::iter::repeat(0.0f32).take(400));

        let out = demod.process_samples(&drifted);
        assert_eq!(out.frames.len(), 1);
        assert!(out.frames[0].crc_ok);
        assert_eq!(out.frames[0].payload, payload);
    }
}
