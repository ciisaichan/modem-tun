//! Adaptive modulation gear tiers (`Vx1Tier`), QC-LDPC code rates (`LdpcRate`),
//! and `V.X2 HyperOFDM` per-subband bitloading profiles (`Vx2Profile`).

/// Adaptive modulation & bandwidth gear tiers negotiated by `V.X1 HyperBand v1.0`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Vx1Tier {
    /// Emergency voiceband fallback when line cutoff < 10.5 kHz (e.g. PSTN 300-3400 Hz filter ON).
    VbPstn4800,
    /// Robust wideband fallback: 8,000 Bd QPSK (1.8-11.0 kHz), 16,000 bps.
    T1Robust16k,
    /// Wideband 16-QAM: 8,000 Bd 16-Square QAM (1.4-10.6 kHz), 32,000 bps.
    T2Wide32k,
    /// Hi-Fi 32-QAM: 12,000 Bd 32-Cross QAM (1.1-14.9 kHz), 60,000 bps.
    T3HiFi60k,
    /// Full 44.1 kHz passband Turbo 32-QAM: 16,000 Bd 32-Cross QAM (0.8-19.2 kHz), 80,000 bps.
    T4Turbo80k,
}

impl Vx1Tier {
    #[allow(dead_code)]
    pub const ALL: [Vx1Tier; 5] = [
        Vx1Tier::T4Turbo80k,
        Vx1Tier::T3HiFi60k,
        Vx1Tier::T2Wide32k,
        Vx1Tier::T1Robust16k,
        Vx1Tier::VbPstn4800,
    ];

    pub fn code(self) -> &'static str {
        match self {
            Vx1Tier::T4Turbo80k => "T4",
            Vx1Tier::T3HiFi60k => "T3",
            Vx1Tier::T2Wide32k => "T2",
            Vx1Tier::T1Robust16k => "T1",
            Vx1Tier::VbPstn4800 => "VB",
        }
    }

    pub fn from_code(s: &str) -> Option<Self> {
        match s.trim() {
            "T4" => Some(Vx1Tier::T4Turbo80k),
            "T3" => Some(Vx1Tier::T3HiFi60k),
            "T2" => Some(Vx1Tier::T2Wide32k),
            "T1" => Some(Vx1Tier::T1Robust16k),
            "VB" => Some(Vx1Tier::VbPstn4800),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Vx1Tier::T4Turbo80k => "VX1-T4 80k 32-QAM",
            Vx1Tier::T3HiFi60k => "VX1-T3 60k 32-QAM",
            Vx1Tier::T2Wide32k => "VX1-T2 32k 16-QAM",
            Vx1Tier::T1Robust16k => "VX1-T1 16k QPSK",
            Vx1Tier::VbPstn4800 => "VX1-VB 4.8k PSTN",
        }
    }

    pub fn bitrate_bps(self) -> u32 {
        match self {
            Vx1Tier::T4Turbo80k => 80_000,
            Vx1Tier::T3HiFi60k => 60_000,
            Vx1Tier::T2Wide32k => 32_000,
            Vx1Tier::T1Robust16k => 16_000,
            Vx1Tier::VbPstn4800 => 4_800,
        }
    }

    #[allow(dead_code)]
    pub fn baud_rate(self) -> u32 {
        match self {
            Vx1Tier::T4Turbo80k => 16_000,
            Vx1Tier::T3HiFi60k => 12_000,
            Vx1Tier::T2Wide32k | Vx1Tier::T1Robust16k => 8_000,
            Vx1Tier::VbPstn4800 => 2_400,
        }
    }
}

/// Systematic Quasi-Cyclic LDPC code rates used by `V.X2 HyperOFDM v2.0`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LdpcRate {
    /// Rate 3/4 (`N=1152, K=864, M=288`, ~6 dB coding gain for noisy / acoustic / PSTN links).
    Rate3_4,
    /// Rate 5/6 (`N=1152, K=960, M=192`, ~5 dB coding gain for Hi-Fi 64-QAM links).
    Rate5_6,
    /// Rate 7/8 (`N=1536, K=1344, M=192`, ~4 dB coding gain for ultra-fast 256/1024-QAM links).
    Rate7_8,
}

impl LdpcRate {
    pub fn label(self) -> &'static str {
        match self {
            LdpcRate::Rate7_8 => "7/8",
            LdpcRate::Rate5_6 => "5/6",
            LdpcRate::Rate3_4 => "3/4",
        }
    }

    pub fn code_char(self) -> char {
        match self {
            LdpcRate::Rate7_8 => '7',
            LdpcRate::Rate5_6 => '5',
            LdpcRate::Rate3_4 => '3',
        }
    }

    pub fn from_code_char(c: char) -> Option<Self> {
        match c {
            '7' => Some(LdpcRate::Rate7_8),
            '5' => Some(LdpcRate::Rate5_6),
            '3' => Some(LdpcRate::Rate3_4),
            _ => None,
        }
    }

    pub fn ratio(self) -> f32 {
        match self {
            LdpcRate::Rate7_8 => 7.0 / 8.0,
            LdpcRate::Rate5_6 => 5.0 / 6.0,
            LdpcRate::Rate3_4 => 3.0 / 4.0,
        }
    }
}

/// Inclusive FFT bin ranges (`k * 93.75 Hz` at 48 kHz, `N=512`) for the 8 `V.X2 HyperOFDM` subbands.
pub const VX2_SUBBANDS: [(usize, usize); 8] = [
    (4, 35),    // SB0: 0.38 - 3.28 kHz (PSTN voiceband)
    (36, 63),   // SB1: 3.38 - 5.91 kHz
    (64, 91),   // SB2: 6.00 - 8.53 kHz
    (92, 119),  // SB3: 8.63 - 11.16 kHz
    (120, 147), // SB4: 11.25 - 13.78 kHz
    (148, 175), // SB5: 13.88 - 16.41 kHz
    (176, 211), // SB6: 16.50 - 19.78 kHz (44.1 kHz upper edge)
    (212, 231), // SB7: 19.88 - 21.66 kHz (48 kHz extended band)
];

/// Fixed 12 comb pilot FFT bin indices spanning all 8 subbands (2 inside SB0 for PSTN SCO tracking).
pub const VX2_PILOT_BINS: [usize; 12] = [10, 28, 46, 66, 86, 106, 126, 146, 166, 186, 206, 224];

/// Negotiated 8-subband bit-loading, LDPC rate, and cyclic prefix profile for `V.X2 HyperOFDM v2.0`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Vx2Profile {
    /// Bits per subcarrier for each of the 8 subbands (`0, 2, 4, 6, 8, or 10`).
    pub subband_bits: [u8; 8],
    pub ldpc_rate: LdpcRate,
    /// Cyclic prefix length in samples (`24`, `32`, `64`, or `96` at 48 kHz).
    pub cp_len: usize,
}

impl Vx2Profile {
    /// Peak 48 kHz clean profile: all 8 subbands at 1024-QAM + LDPC 7/8 (~169.3k net / 193.4k raw).
    pub fn turbo_48k_1024qam() -> Self {
        Self {
            subband_bits: [10; 8],
            ldpc_rate: LdpcRate::Rate7_8,
            cp_len: 24,
        }
    }

    /// Clean 44.1 kHz profile: SB0..SB6 (0.38-19.78 kHz) at 1024-QAM + LDPC 7/8 (~152.1k net / 173.8k raw).
    #[allow(dead_code)]
    pub fn clean_44k_1024qam() -> Self {
        Self {
            subband_bits: [10, 10, 10, 10, 10, 10, 10, 0],
            ldpc_rate: LdpcRate::Rate7_8,
            cp_len: 32,
        }
    }

    /// Ultra-robust QPSK-OFDM profile used for handshake capability exchange (`SB0..SB6` or `SB0`).
    pub fn robust_control(wideband: bool) -> Self {
        Self {
            subband_bits: if wideband {
                [2, 2, 2, 2, 2, 2, 0, 0]
            } else {
                [2, 0, 0, 0, 0, 0, 0, 0]
            },
            ldpc_rate: LdpcRate::Rate3_4,
            cp_len: 96,
        }
    }

    /// Recommend optimal per-subband bit-loading, LDPC rate, and CP length from measured 8-subband
    /// SNRs (dB) and relative passband attenuation (dB below the strongest subband).
    pub fn from_subband_snrs(snr_db: &[f32; 8], atten_db: &[f32; 8]) -> Self {
        let mut bits = [0u8; 8];
        for i in 0..8 {
            // Shut off severely rolled-off subbands (>18 dB below reference passband).
            if atten_db[i] > 18.0 {
                bits[i] = 0;
                continue;
            }
            let s = snr_db[i];
            bits[i] = if s >= 35.5 {
                10 // 1024-QAM
            } else if s >= 29.0 {
                8 // 256-QAM
            } else if s >= 22.0 {
                6 // 64-QAM
            } else if s >= 15.0 {
                4 // 16-QAM
            } else if s >= 7.5 {
                2 // QPSK
            } else {
                0
            };
        }
        // Guarantee at least SB0 QPSK fallback if the entire probe was noisy.
        if bits.iter().all(|&b| b == 0) {
            bits[0] = 2;
        }

        let active_cnt = bits.iter().filter(|&&b| b > 0).count();
        let min_active_bits = bits.iter().copied().filter(|&b| b > 0).min().unwrap_or(2);
        let max_active_bits = bits.iter().copied().max().unwrap_or(2);

        let ldpc_rate = if active_cnt <= 2 {
            // Narrowband / PSTN path: maximize reliability with Rate 3/4.
            LdpcRate::Rate3_4
        } else if min_active_bits >= 8 {
            LdpcRate::Rate7_8
        } else if max_active_bits >= 6 && min_active_bits >= 6 {
            LdpcRate::Rate5_6
        } else {
            LdpcRate::Rate3_4
        };

        let cp_len = if active_cnt <= 2 {
            96 // Steep PSTN IIR group delay protection
        } else if bits[7] >= 8 && min_active_bits >= 8 {
            24 // Clean flat 48 kHz wired/virtual interface
        } else if min_active_bits >= 6 {
            32 // Clean 44.1 kHz / moderate wideband
        } else {
            64 // Acoustic / dispersive room protection
        };

        Self {
            subband_bits: bits,
            ldpc_rate,
            cp_len,
        }
    }

    /// Take the symmetric worst-case intersection of `A->B` and `B->A` profiles.
    pub fn intersect(self, other: Self) -> Self {
        let mut bits = [0u8; 8];
        for i in 0..8 {
            bits[i] = self.subband_bits[i].min(other.subband_bits[i]);
        }
        if bits.iter().all(|&b| b == 0) {
            bits[0] = 2;
        }
        Self {
            subband_bits: bits,
            ldpc_rate: self.ldpc_rate.min(other.ldpc_rate),
            cp_len: self.cp_len.max(other.cp_len),
        }
    }

    /// Raw bits carried per single 512-pt OFDM data symbol across all active non-pilot bins.
    pub fn raw_bits_per_symbol(&self) -> usize {
        let mut total = 0usize;
        for (sb_idx, &(lo, hi)) in VX2_SUBBANDS.iter().enumerate() {
            let b = self.subband_bits[sb_idx] as usize;
            if b == 0 {
                continue;
            }
            for bin in lo..=hi {
                if !VX2_PILOT_BINS.contains(&bin) {
                    total += b;
                }
            }
        }
        total
    }

#[allow(dead_code)]
    /// Number of active non-pilot data subcarriers.
    pub fn active_data_bins(&self) -> usize {
        let mut count = 0usize;
        for (sb_idx, &(lo, hi)) in VX2_SUBBANDS.iter().enumerate() {
            if self.subband_bits[sb_idx] == 0 {
                continue;
            }
            for bin in lo..=hi {
                if !VX2_PILOT_BINS.contains(&bin) {
                    count += 1;
                }
            }
        }
        count
    }

    /// Uncoded physical-layer throughput in bps (excluding STS/LTS preamble).
    pub fn raw_bitrate_bps(&self) -> u32 {
        let sym_samples = 512 + self.cp_len;
        let sym_rate = 48_000.0 / sym_samples as f64;
        (self.raw_bits_per_symbol() as f64 * sym_rate).round() as u32
    }

    /// Net coded throughput in bps after QC-LDPC redundancy.
    pub fn net_bitrate_bps(&self) -> u32 {
        (self.raw_bitrate_bps() as f32 * self.ldpc_rate.ratio()).round() as u32
    }

    /// Highest active bits/subcarrier (`2, 4, 6, 8, or 10`), used for Constellation rendering & labels.
    pub fn dominant_bits_per_sc(&self) -> u8 {
        self.subband_bits.iter().copied().max().unwrap_or(2).max(2)
    }

    pub fn dominant_qam_name(&self) -> &'static str {
        match self.dominant_bits_per_sc() {
            10 => "1024-QAM",
            8 => "256-QAM",
            6 => "64-QAM",
            4 => "16-QAM",
            _ => "QPSK",
        }
    }

    /// Active passband lower and upper frequencies in Hz for FFT visual markers.
    pub fn active_band_hz(&self) -> (f32, f32) {
        let df = 48_000.0 / 512.0;
        let mut lo_bin = 4usize;
        let mut hi_bin = 35usize;
        let mut found = false;
        for (i, &(lo, hi)) in VX2_SUBBANDS.iter().enumerate() {
            if self.subband_bits[i] > 0 {
                if !found {
                    lo_bin = lo;
                    found = true;
                }
                hi_bin = hi;
            }
        }
        (lo_bin as f32 * df, hi_bin as f32 * df)
    }

    /// Encode into a compact 16-byte ASCII token like `"AAAAAAAA:7:24"` for handshake negotiation.
    pub fn encode_compact(&self) -> String {
        let mut bl = String::with_capacity(8);
        for &b in &self.subband_bits {
            let ch = match b {
                10 => 'A',
                8 => '8',
                6 => '6',
                4 => '4',
                2 => '2',
                _ => '0',
            };
            bl.push(ch);
        }
        format!("{}:{}:{}", bl, self.ldpc_rate.code_char(), self.cp_len)
    }

    /// Decode a compact token produced by [`Self::encode_compact`].
    pub fn decode_compact(s: &str) -> Option<Self> {
        let mut parts = s.trim().split(':');
        let bl = parts.next()?;
        let rate_s = parts.next()?;
        let cp_s = parts.next()?;
        if bl.len() != 8 {
            return None;
        }
        let mut subband_bits = [0u8; 8];
        for (i, ch) in bl.chars().enumerate() {
            subband_bits[i] = match ch {
                'A' | 'a' => 10,
                '8' => 8,
                '6' => 6,
                '4' => 4,
                '2' => 2,
                '0' => 0,
                _ => return None,
            };
        }
        let ldpc_rate = LdpcRate::from_code_char(rate_s.chars().next()?)?;
        let cp_len: usize = cp_s.parse().ok()?;
        if !matches!(cp_len, 24 | 32 | 64 | 96) {
            return None;
        }
        Some(Self {
            subband_bits,
            ldpc_rate,
            cp_len,
        })
    }

    /// Human-readable status badge (e.g. `"VX2 169k 1024-QAM [7/8]"`).
    pub fn label(&self) -> String {
        let kbps = self.net_bitrate_bps() as f32 / 1000.0;
        format!(
            "VX2 {:.1}k {} [{}]",
            kbps,
            self.dominant_qam_name(),
            self.ldpc_rate.label()
        )
    }

    /// Pack this complete `Vx2Profile` into 4 compact bytes for the per-frame `V.X2` `SIG` header.
    pub fn pack_bytes(&self) -> [u8; 4] {
        let mut bits24: u32 = 0;
        for (i, &b) in self.subband_bits.iter().enumerate() {
            let code: u32 = match b {
                2 => 1,
                4 => 2,
                6 => 3,
                8 => 4,
                10 => 5,
                _ => 0,
            };
            bits24 |= (code & 0x7) << (i * 3);
        }
        let rate_code: u8 = match self.ldpc_rate {
            LdpcRate::Rate3_4 => 0,
            LdpcRate::Rate5_6 => 1,
            LdpcRate::Rate7_8 => 2,
        };
        let cp_code: u8 = match self.cp_len {
            24 => 0,
            32 => 1,
            64 => 2,
            _ => 3, // 96
        };
        [
            ((bits24 >> 16) & 0xFF) as u8,
            ((bits24 >> 8) & 0xFF) as u8,
            (bits24 & 0xFF) as u8,
            (rate_code << 6) | (cp_code << 4),
        ]
    }

    /// Unpack 4 bytes from a per-frame `V.X2` `SIG` header back into a validated [`Vx2Profile`].
    pub fn unpack_bytes(bytes: [u8; 4]) -> Option<Self> {
        let bits24 = ((bytes[0] as u32) << 16) | ((bytes[1] as u32) << 8) | (bytes[2] as u32);
        let mut subband_bits = [0u8; 8];
        for (i, slot) in subband_bits.iter_mut().enumerate() {
            let code = (bits24 >> (i * 3)) & 0x7;
            *slot = match code {
                0 => 0,
                1 => 2,
                2 => 4,
                3 => 6,
                4 => 8,
                5 => 10,
                _ => return None,
            };
        }
        if subband_bits.iter().all(|&b| b == 0) {
            return None;
        }
        let ldpc_rate = match (bytes[3] >> 6) & 0x3 {
            0 => LdpcRate::Rate3_4,
            1 => LdpcRate::Rate5_6,
            2 => LdpcRate::Rate7_8,
            _ => return None,
        };
        let cp_len = match (bytes[3] >> 4) & 0x3 {
            0 => 24,
            1 => 32,
            2 => 64,
            _ => 96,
        };
        Some(Self {
            subband_bits,
            ldpc_rate,
            cp_len,
        })
    }

    /// Step down one conservative modulation notch on active subbands (used by SRA on CRC burst).
    pub fn step_down_one_notch(&self) -> Self {
        let mut bits = self.subband_bits;
        let mut changed = false;
        let max_b = bits.iter().copied().max().unwrap_or(2);
        if max_b > 2 {
            for b in &mut bits {
                if *b == max_b {
                    *b -= 2;
                    changed = true;
                }
            }
        }
        let ldpc_rate = if !changed {
            match self.ldpc_rate {
                LdpcRate::Rate7_8 => LdpcRate::Rate5_6,
                _ => LdpcRate::Rate3_4,
            }
        } else if bits.iter().copied().max().unwrap_or(2) <= 4 {
            LdpcRate::Rate3_4
        } else {
            self.ldpc_rate
        };
        let cp_len = if self.cp_len < 64 { 64 } else { self.cp_len };
        Self {
            subband_bits: bits,
            ldpc_rate,
            cp_len,
        }
    }
}
