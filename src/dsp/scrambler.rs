//! Authentic ITU-T self-synchronizing scramblers (V.22 / V.22bis and V.29 / V.32)
//! plus the 9-bit LFSR whitener used by FSK modes.

/// Scrambler polynomial family attached to a modem standard.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ScramblerKind {
    /// 9-bit additive LFSR whitener (`x^9 + x^5 + 1`, used for FSK burst framing).
    Lfsr9,
    /// ITU-T V.22 / V.22bis 17-bit self-synchronizing scrambler (`1 + x^-14 + x^-17`).
    ItuV22,
    /// ITU-T V.29 & V.32 Calling-modem (`GPC`) 23-bit self-synchronizing scrambler (`1 + x^-18 + x^-23`).
    ItuV29V32,
    /// ITU-T V.32 §3.1 Answering-modem (`GPA`) 23-bit self-synchronizing scrambler (`1 + x^-5 + x^-23`).
    ItuV32Answer,
}

impl ScramblerKind {
    /// Scramble a byte buffer in place (MSB-first bit order).
    pub fn scramble_bytes(self, data: &mut [u8]) {
        match self {
            ScramblerKind::Lfsr9 => lfsr9_xor(data),
            ScramblerKind::ItuV22 => itu_scramble(data, 13, 16, 0x0001_FFFF),
            ScramblerKind::ItuV29V32 => itu_scramble(data, 17, 22, 0x007F_FFFF),
            ScramblerKind::ItuV32Answer => itu_scramble(data, 4, 22, 0x007F_FFFF),
        }
    }

    /// Descramble a byte buffer in place (MSB-first bit order).
    pub fn descramble_bytes(self, data: &mut [u8]) {
        match self {
            ScramblerKind::Lfsr9 => lfsr9_xor(data),
            ScramblerKind::ItuV22 => itu_descramble(data, 13, 16, 0x0001_FFFF),
            ScramblerKind::ItuV29V32 => itu_descramble(data, 17, 22, 0x007F_FFFF),
            ScramblerKind::ItuV32Answer => itu_descramble(data, 4, 22, 0x007F_FFFF),
        }
    }
}

/// Self-inverse 9-bit additive LFSR whitener (`x^9 + x^5 + 1`, seed `0x1FF`).
fn lfsr9_xor(data: &mut [u8]) {
    let mut lfsr: u16 = 0x01FF;
    for byte in data.iter_mut() {
        let mut mask: u8 = 0;
        for bit in (0..8).rev() {
            let out_bit = (lfsr & 1) as u8;
            mask |= out_bit << bit;
            let feedback = ((lfsr & 1) ^ ((lfsr >> 5) & 1)) & 1;
            lfsr = (lfsr >> 1) | (feedback << 8);
        }
        *byte ^= mask;
    }
}

/// ITU-T multiplicative (self-synchronizing) scrambler:
/// `y[k] = x[k] ^ y[k - (tap_a + 1)] ^ y[k - (tap_b + 1)]`.
fn itu_scramble(data: &mut [u8], tap_a: u32, tap_b: u32, mask: u32) {
    // Non-zero deterministic initial state per burst ensures rich transitions even on leading zeros.
    let mut reg: u32 = mask;
    for byte in data.iter_mut() {
        let mut out_byte = 0u8;
        for bit in (0..8).rev() {
            let x = ((*byte >> bit) & 1) as u32;
            let y = x ^ ((reg >> tap_a) & 1) ^ ((reg >> tap_b) & 1);
            reg = ((reg << 1) | y) & mask;
            out_byte |= (y as u8) << bit;
        }
        *byte = out_byte;
    }
}

/// ITU-T multiplicative (self-synchronizing) descrambler:
/// `x[k] = y[k] ^ y[k - (tap_a + 1)] ^ y[k - (tap_b + 1)]`.
fn itu_descramble(data: &mut [u8], tap_a: u32, tap_b: u32, mask: u32) {
    let mut reg: u32 = mask;
    for byte in data.iter_mut() {
        let mut out_byte = 0u8;
        for bit in (0..8).rev() {
            let y = ((*byte >> bit) & 1) as u32;
            let x = y ^ ((reg >> tap_a) & 1) ^ ((reg >> tap_b) & 1);
            reg = ((reg << 1) | y) & mask;
            out_byte |= (x as u8) << bit;
        }
        *byte = out_byte;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_scramblers_roundtrip_and_whiten_zeros() {
        for kind in [
            ScramblerKind::Lfsr9,
            ScramblerKind::ItuV22,
            ScramblerKind::ItuV29V32,
            ScramblerKind::ItuV32Answer,
        ] {
            let orig = vec![0u8; 64];
            let mut buf = orig.clone();
            kind.scramble_bytes(&mut buf);
            assert!(
                buf.iter().any(|&b| b != 0),
                "{:?} should whiten all-zero input",
                kind
            );
            kind.descramble_bytes(&mut buf);
            assert_eq!(buf, orig, "{:?} failed lossless roundtrip", kind);
        }
    }

    #[test]
    fn itu_scramblers_self_sync_after_bit_error() {
        // Flip a bit in the first byte; after 23 bits (~3 bytes) the descrambler recovers exact bits.
        for kind in [
            ScramblerKind::ItuV22,
            ScramblerKind::ItuV29V32,
            ScramblerKind::ItuV32Answer,
        ] {
            let orig: Vec<u8> = (0u8..40).collect();
            let mut buf = orig.clone();
            kind.scramble_bytes(&mut buf);
            buf[0] ^= 0x80; // Inject 1-bit error at bit 0.
            kind.descramble_bytes(&mut buf);
            assert_eq!(&buf[6..], &orig[6..], "{:?} did not self-synchronize", kind);
        }
    }
}
