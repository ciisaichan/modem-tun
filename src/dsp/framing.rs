//! Data-link framing, 9-bit LFSR data whitening, CRC-8 header protection, CRC-32 payload
//! integrity checks, and IP packet summary formatting for the GUI inspector.

use crate::dsp::MAX_FRAME_PAYLOAD;

/// Frame type flags carried in the 4-byte frame header.
pub const FLAG_IPV4: u8 = 0x01;
pub const FLAG_IPV6: u8 = 0x02;
pub const FLAG_TEST: u8 = 0x03;

/// Fixed header size: `[flags(1), len_hi(1), len_lo(1), hdr_crc8(1)]`.
pub const HEADER_LEN: usize = 4;

/// Trailing CRC-32 checksum length in bytes.
pub const CRC32_LEN: usize = 4;

/// Decoded frame header metadata.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct FrameHeader {
    pub flags: u8,
    pub payload_len: usize,
}

/// Compute CRC-8 (polynomial `0x07`, init `0x00`) over the given bytes.
pub fn crc8(data: &[u8]) -> u8 {
    let mut crc: u8 = 0x00;
    for &byte in data {
        crc ^= byte;
        for _ in 0..8 {
            if (crc & 0x80) != 0 {
                crc = (crc << 1) ^ 0x07;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Apply (or reverse) a self-inverse 9-bit LFSR scrambler (`x^9 + x^5 + 1`, seed `0x1FF`).
///
/// Data whitening prevents long runs of identical zero bytes (common in IP headers and
/// ICMP echo payloads) from producing flat single-tone carriers.
pub fn whiten_in_place(data: &mut [u8]) {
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

/// Encode a payload into a framed byte vector (header + whitened payload + CRC-32).
///
/// The physical layer prepends the alternating preamble and unwhitened 32-bit sync word.
pub fn encode_frame(flags: u8, payload: &[u8]) -> Vec<u8> {
    assert!(
        payload.len() <= MAX_FRAME_PAYLOAD,
        "Payload length {} exceeds MAX_FRAME_PAYLOAD {}",
        payload.len(),
        MAX_FRAME_PAYLOAD
    );
    let len_u16 = payload.len() as u16;
    let hdr3 = [flags, (len_u16 >> 8) as u8, (len_u16 & 0xFF) as u8];
    let hcrc = crc8(&hdr3);

    // Compute CRC-32 over `[flags, len_hi, len_lo, raw_payload]`.
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&hdr3);
    hasher.update(payload);
    let checksum = hasher.finalize().to_be_bytes();

    // Whiten payload + CRC-32 together so every byte after the header has balanced transitions.
    let mut body = Vec::with_capacity(payload.len() + CRC32_LEN);
    body.extend_from_slice(payload);
    body.extend_from_slice(&checksum);
    whiten_in_place(&mut body);

    let mut frame = Vec::with_capacity(HEADER_LEN + body.len());
    frame.extend_from_slice(&hdr3);
    frame.push(hcrc);
    frame.extend_from_slice(&body);
    frame
}

/// Validate and parse the 4-byte frame header.
pub fn parse_header(hdr: &[u8; HEADER_LEN]) -> Option<FrameHeader> {
    if crc8(&hdr[0..3]) != hdr[3] {
        return None;
    }
    let flags = hdr[0];
    if flags != FLAG_IPV4 && flags != FLAG_IPV6 && flags != FLAG_TEST {
        return None;
    }
    let payload_len = u16::from_be_bytes([hdr[1], hdr[2]]) as usize;
    if payload_len > MAX_FRAME_PAYLOAD {
        return None;
    }
    Some(FrameHeader { flags, payload_len })
}

/// De-whiten and verify CRC-32 on a received frame body (`payload + 4-byte CRC-32`).
///
/// Returns `(payload_bytes, crc_ok)`.
pub fn decode_body(header: FrameHeader, whitened_body: &[u8]) -> (Vec<u8>, bool) {
    if whitened_body.len() != header.payload_len + CRC32_LEN {
        return (Vec::new(), false);
    }
    let mut body = whitened_body.to_vec();
    whiten_in_place(&mut body);
    let (payload, crc_bytes) = body.split_at(header.payload_len);

    let len_u16 = header.payload_len as u16;
    let hdr3 = [header.flags, (len_u16 >> 8) as u8, (len_u16 & 0xFF) as u8];
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&hdr3);
    hasher.update(payload);
    let expected = hasher.finalize().to_be_bytes();

    let crc_ok = crc_bytes == expected;
    (payload.to_vec(), crc_ok)
}

/// Produce a short human-readable `(protocol, summary)` pair for the GUI Packet Inspector.
pub fn summarize_packet(flags: u8, payload: &[u8]) -> (String, String) {
    if flags == FLAG_TEST {
        let text = String::from_utf8_lossy(payload);
        return ("TEST".to_string(), format!("Modem test frame: \"{}\"", text));
    }
    if flags == FLAG_IPV6 || (!payload.is_empty() && (payload[0] >> 4) == 6) {
        return ("IPv6".to_string(), format!("IPv6 packet ({} bytes)", payload.len()));
    }
    if payload.len() < 20 || (payload[0] >> 4) != 4 {
        return ("RAW".to_string(), format!("Raw payload ({} bytes)", payload.len()));
    }

    let ihl = ((payload[0] & 0x0F) as usize) * 4;
    let proto = payload[9];
    let src = format!(
        "{}.{}.{}.{}",
        payload[12], payload[13], payload[14], payload[15]
    );
    let dst = format!(
        "{}.{}.{}.{}",
        payload[16], payload[17], payload[18], payload[19]
    );

    match proto {
        1 => {
            // ICMP
            if payload.len() >= ihl + 8 {
                let icmp_type = payload[ihl];
                let seq = u16::from_be_bytes([payload[ihl + 6], payload[ihl + 7]]);
                let kind = match icmp_type {
                    8 => format!("Echo Request seq={}", seq),
                    0 => format!("Echo Reply seq={}", seq),
                    3 => "Dest Unreachable".to_string(),
                    11 => "Time Exceeded".to_string(),
                    other => format!("Type {}", other),
                };
                ("ICMP".to_string(), format!("{} -> {} ({})", src, dst, kind))
            } else {
                ("ICMP".to_string(), format!("{} -> {}", src, dst))
            }
        }
        6 => {
            // TCP
            if payload.len() >= ihl + 14 {
                let sport = u16::from_be_bytes([payload[ihl], payload[ihl + 1]]);
                let dport = u16::from_be_bytes([payload[ihl + 2], payload[ihl + 3]]);
                let tcp_flags = payload[ihl + 13];
                let mut f = Vec::new();
                if tcp_flags & 0x02 != 0 {
                    f.push("SYN");
                }
                if tcp_flags & 0x10 != 0 {
                    f.push("ACK");
                }
                if tcp_flags & 0x08 != 0 {
                    f.push("PSH");
                }
                if tcp_flags & 0x01 != 0 {
                    f.push("FIN");
                }
                if tcp_flags & 0x04 != 0 {
                    f.push("RST");
                }
                let flag_str = if f.is_empty() {
                    "DATA".to_string()
                } else {
                    f.join(",")
                };
                (
                    "TCP".to_string(),
                    format!("{}:{} -> {}:{} [{}]", src, sport, dst, dport, flag_str),
                )
            } else {
                ("TCP".to_string(), format!("{} -> {}", src, dst))
            }
        }
        17 => {
            // UDP
            if payload.len() >= ihl + 8 {
                let sport = u16::from_be_bytes([payload[ihl], payload[ihl + 1]]);
                let dport = u16::from_be_bytes([payload[ihl + 2], payload[ihl + 3]]);
                (
                    "UDP".to_string(),
                    format!("{}:{} -> {}:{}", src, sport, dst, dport),
                )
            } else {
                ("UDP".to_string(), format!("{} -> {}", src, dst))
            }
        }
        other => (
            format!("IP({})", other),
            format!("{} -> {} ({} bytes)", src, dst, payload.len()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip_and_whitening() {
        let zeros = vec![0u8; 84];
        let encoded = encode_frame(FLAG_IPV4, &zeros);
        // Whitened payload should not stay all zeros.
        assert!(encoded[HEADER_LEN..].iter().any(|&b| b != 0));

        let hdr: [u8; 4] = encoded[0..4].try_into().unwrap();
        let parsed = parse_header(&hdr).expect("header should parse");
        assert_eq!(parsed.flags, FLAG_IPV4);
        assert_eq!(parsed.payload_len, 84);

        let (decoded, ok) = decode_body(parsed, &encoded[HEADER_LEN..]);
        assert!(ok);
        assert_eq!(decoded, zeros);
    }

    #[test]
    fn corrupt_header_and_payload_detected() {
        let payload = b"hello dial-up world!".to_vec();
        let mut encoded = encode_frame(FLAG_TEST, &payload);

        // Corrupt length byte -> header CRC-8 rejects it.
        encoded[2] ^= 0x04;
        let bad_hdr: [u8; 4] = encoded[0..4].try_into().unwrap();
        assert!(parse_header(&bad_hdr).is_none());

        // Restore header and corrupt payload bit -> CRC-32 rejects it.
        encoded[2] ^= 0x04;
        let good_hdr: [u8; 4] = encoded[0..4].try_into().unwrap();
        let parsed = parse_header(&good_hdr).unwrap();
        encoded[HEADER_LEN + 3] ^= 0x01;
        let (_decoded, ok) = decode_body(parsed, &encoded[HEADER_LEN..]);
        assert!(!ok);
    }
}
