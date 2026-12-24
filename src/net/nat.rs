//! Stateless IPv4 Loopback NAT for single-Mac dual-`utun` testing.
//!
//! Because macOS lacks network namespaces, assigning `10.66.0.1` to `utunA` and `10.66.0.2`
//! to `utunB` on the same host causes the kernel to short-circuit traffic via `lo0`.
//! Instead, we configure:
//! - `utunA`: local `10.66.0.1`, peer `10.66.0.2`
//! - `utunB`: local `10.66.1.1`, peer `10.66.1.2`
//!
//! Packets leaving `utunA` (`10.66.0.1 -> 10.66.0.2`) traverse the audio modem to Node B,
//! where this module rewrites them to (`10.66.1.2 -> 10.66.1.1`) and recalculates IPv4,
//! TCP, and UDP checksums before injecting into `utunB`. Replies reverse the mapping on
//! arrival at Node A.

use std::net::Ipv4Addr;

/// Address translation rule applied to an arriving IPv4 packet before `utun` injection.
#[derive(Copy, Clone, Debug)]
pub struct LoopbackNatRule {
    pub match_src: Ipv4Addr,
    pub match_dst: Ipv4Addr,
    pub new_src: Ipv4Addr,
    pub new_dst: Ipv4Addr,
}

impl LoopbackNatRule {
    /// Rewrite packet arriving at Node B (from Node A): `10.66.0.1->10.66.0.2` => `10.66.1.2->10.66.1.1`.
    pub fn for_node_b_rx() -> Self {
        Self {
            match_src: Ipv4Addr::new(10, 66, 0, 1),
            match_dst: Ipv4Addr::new(10, 66, 0, 2),
            new_src: Ipv4Addr::new(10, 66, 1, 2),
            new_dst: Ipv4Addr::new(10, 66, 1, 1),
        }
    }

    /// Rewrite packet arriving at Node A (from Node B): `10.66.1.1->10.66.1.2` => `10.66.0.2->10.66.0.1`.
    pub fn for_node_a_rx() -> Self {
        Self {
            match_src: Ipv4Addr::new(10, 66, 1, 1),
            match_dst: Ipv4Addr::new(10, 66, 1, 2),
            new_src: Ipv4Addr::new(10, 66, 0, 2),
            new_dst: Ipv4Addr::new(10, 66, 0, 1),
        }
    }

    /// Apply stateless NAT in place and update IPv4/TCP/UDP checksums if the packet matches.
    pub fn apply(&self, packet: &mut [u8]) -> bool {
        if packet.len() < 20 || (packet[0] >> 4) != 4 {
            return false;
        }
        let ihl = ((packet[0] & 0x0F) as usize) * 4;
        if ihl < 20 || packet.len() < ihl {
            return false;
        }

        let src = Ipv4Addr::new(packet[12], packet[13], packet[14], packet[15]);
        let dst = Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]);
        if src != self.match_src || dst != self.match_dst {
            return false;
        }

        packet[12..16].copy_from_slice(&self.new_src.octets());
        packet[16..20].copy_from_slice(&self.new_dst.octets());

        // Recompute IPv4 header checksum.
        packet[10] = 0;
        packet[11] = 0;
        let ip_csum = internet_checksum(&packet[0..ihl]);
        packet[10..12].copy_from_slice(&ip_csum.to_be_bytes());

        // Only update L4 checksum on non-fragmented or initial fragment packets.
        let frag_offset = u16::from_be_bytes([packet[6], packet[7]]) & 0x1FFF;
        if frag_offset != 0 {
            return true;
        }

        let total_len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
        let l4_end = total_len.min(packet.len());
        if l4_end <= ihl {
            return true;
        }

        let proto = packet[9];
        match proto {
            6 => {
                // TCP
                if l4_end >= ihl + 20 {
                    packet[ihl + 16] = 0;
                    packet[ihl + 17] = 0;
                    let csum = transport_checksum(self.new_src, self.new_dst, 6, &packet[ihl..l4_end]);
                    packet[ihl + 16..ihl + 18].copy_from_slice(&csum.to_be_bytes());
                }
            }
            17 => {
                // UDP (only recalculate when checksum was non-zero per RFC 768).
                if l4_end >= ihl + 8 && (packet[ihl + 6] != 0 || packet[ihl + 7] != 0) {
                    packet[ihl + 6] = 0;
                    packet[ihl + 7] = 0;
                    let mut csum =
                        transport_checksum(self.new_src, self.new_dst, 17, &packet[ihl..l4_end]);
                    if csum == 0 {
                        csum = 0xFFFF;
                    }
                    packet[ihl + 6..ihl + 8].copy_from_slice(&csum.to_be_bytes());
                }
            }
            _ => {
                // ICMP checksum does not include an IP pseudo-header, so no L4 rewrite is needed.
            }
        }

        true
    }
}

fn sum_words(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    let mut chunks = data.chunks_exact(2);
    for chunk in &mut chunks {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }
    if let Some(&rem) = chunks.remainder().first() {
        sum += (rem as u32) << 8;
    }
    sum
}

fn fold_checksum(mut sum: u32) -> u16 {
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

/// Standard RFC 1071 16-bit ones'-complement Internet checksum.
pub fn internet_checksum(data: &[u8]) -> u16 {
    fold_checksum(sum_words(data))
}

/// RFC 793 / RFC 768 IPv4 pseudo-header + transport segment checksum.
pub fn transport_checksum(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, segment: &[u8]) -> u16 {
    let mut sum = sum_words(&src.octets());
    sum += sum_words(&dst.octets());
    sum += proto as u32;
    sum += segment.len() as u32;
    sum += sum_words(segment);
    fold_checksum(sum)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_ipv4_tcp(src: Ipv4Addr, dst: Ipv4Addr, payload: &[u8]) -> Vec<u8> {
        let total_len = (20 + 20 + payload.len()) as u16;
        let mut pkt = vec![0u8; total_len as usize];
        pkt[0] = 0x45; // IPv4, IHL=5
        pkt[2..4].copy_from_slice(&total_len.to_be_bytes());
        pkt[8] = 64; // TTL
        pkt[9] = 6; // TCP
        pkt[12..16].copy_from_slice(&src.octets());
        pkt[16..20].copy_from_slice(&dst.octets());
        let ip_csum = internet_checksum(&pkt[0..20]);
        pkt[10..12].copy_from_slice(&ip_csum.to_be_bytes());

        // Minimal TCP header (src port 40000 -> dst port 8080, SYN)
        pkt[20..22].copy_from_slice(&40000u16.to_be_bytes());
        pkt[22..24].copy_from_slice(&8080u16.to_be_bytes());
        pkt[32] = 0x50; // data offset = 5 words
        pkt[33] = 0x02; // SYN
        pkt[34..36].copy_from_slice(&65535u16.to_be_bytes());
        pkt[40..].copy_from_slice(payload);

        let tcp_csum = transport_checksum(src, dst, 6, &pkt[20..]);
        pkt[36..38].copy_from_slice(&tcp_csum.to_be_bytes());
        pkt
    }

    #[test]
    fn tcp_nat_rewrite_and_checksum_validity() {
        let mut pkt = build_ipv4_tcp(
            Ipv4Addr::new(10, 66, 0, 1),
            Ipv4Addr::new(10, 66, 0, 2),
            b"GET / HTTP/1.0\r\n\r\n",
        );
        let rule = LoopbackNatRule::for_node_b_rx();
        assert!(rule.apply(&mut pkt));

        assert_eq!(&pkt[12..16], &[10, 66, 1, 2]);
        assert_eq!(&pkt[16..20], &[10, 66, 1, 1]);
        // Valid RFC 1071 checksums verify to 0x0000 when computed over the entire header/segment.
        assert_eq!(internet_checksum(&pkt[0..20]), 0);
        assert_eq!(
            transport_checksum(
                Ipv4Addr::new(10, 66, 1, 2),
                Ipv4Addr::new(10, 66, 1, 1),
                6,
                &pkt[20..]
            ),
            0
        );
    }

    #[test]
    fn udp_nat_rewrite_and_checksum_validity() {
        let src = Ipv4Addr::new(10, 66, 1, 1);
        let dst = Ipv4Addr::new(10, 66, 1, 2);
        let payload = b"hello";
        let udp_len = (8 + payload.len()) as u16;
        let total_len = 20 + udp_len;
        let mut pkt = vec![0u8; total_len as usize];
        pkt[0] = 0x45;
        pkt[2..4].copy_from_slice(&total_len.to_be_bytes());
        pkt[8] = 64;
        pkt[9] = 17; // UDP
        pkt[12..16].copy_from_slice(&src.octets());
        pkt[16..20].copy_from_slice(&dst.octets());
        let ip_csum = internet_checksum(&pkt[0..20]);
        pkt[10..12].copy_from_slice(&ip_csum.to_be_bytes());

        pkt[20..22].copy_from_slice(&5000u16.to_be_bytes());
        pkt[22..24].copy_from_slice(&5001u16.to_be_bytes());
        pkt[24..26].copy_from_slice(&udp_len.to_be_bytes());
        pkt[28..].copy_from_slice(payload);
        let udp_csum = transport_checksum(src, dst, 17, &pkt[20..]);
        pkt[26..28].copy_from_slice(&udp_csum.to_be_bytes());

        let rule = LoopbackNatRule::for_node_a_rx();
        assert!(rule.apply(&mut pkt));
        assert_eq!(internet_checksum(&pkt[0..20]), 0);
        assert_eq!(
            transport_checksum(
                Ipv4Addr::new(10, 66, 0, 2),
                Ipv4Addr::new(10, 66, 0, 1),
                17,
                &pkt[20..]
            ),
            0
        );
    }
}
