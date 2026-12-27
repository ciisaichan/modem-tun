//! ITU-T V.42 (LAPM-style sliding-window ARQ error control) & V.42bis-style LZ77 data compression.
//!
//! Provides authentic dial-up modem link-layer reliability and transparent compression above the
//! physical FSK / QAM / OFDM frame layer:
//! - **V.42 LAPM ARQ**: 8-bit wrapping sequence numbers (`N(S)` / `N(R)`), piggybacked cumulative
//!   acknowledgements on outbound I-frames, selective-ACK bitmap (`SACK`) + immediate `REJ` NACK
//!   on CRC errors or sequence gaps, adaptive `T401` retransmission timer calibrated to link rate,
//!   and 8-slot in-order receiver reassembly with duplicate suppression.
//! - **V.42bis Compression**: Fast zero-dependency 1024-byte sliding-window LZ77 codec with
//!   automatic transparent fallback whenever a payload is incompressible (guaranteed zero expansion).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::dsp::framing::{FLAG_V42_I, FLAG_V42_S};
use crate::dsp::MAX_FRAME_PAYLOAD;

/// V.42 I-frame inner header length: `[seq(1), nr(1), ctrl(1), inner_flags(1)]`.
pub const V42_I_HDR_LEN: usize = 4;
/// V.42 S-frame length: `[s_type(1), nr(1), sack_mask(1), reserved(1)]`.
pub const V42_S_LEN: usize = 4;

/// Control bitmask flags inside a V.42 I-frame header.
pub const V42_CTRL_COMPRESSED: u8 = 0x01;
pub const V42_CTRL_ACK_VALID: u8 = 0x02;
pub const V42_CTRL_REJ_HINT: u8 = 0x04;

/// Supervisory S-frame sub-types.
pub const V42_S_RR: u8 = 0x01;
pub const V42_S_REJ: u8 = 0x02;
pub const V42_S_DISC: u8 = 0x03;
pub const V42_S_KEEPALIVE: u8 = 0x04;

/// Build a 4-byte V.42 `DISC` supervisory control frame (`FLAG_V42_S`) for graceful remote hangup.
pub fn build_disc_frame() -> (u8, Vec<u8>) {
    (FLAG_V42_S, vec![V42_S_DISC, 0, 0, 0])
}

/// Build a 4-byte V.42 `KEEPALIVE` (`T403` idle probe) supervisory frame (`FLAG_V42_S`).
pub fn build_keepalive_frame(nr: u8) -> (u8, Vec<u8>) {
    (FLAG_V42_S, vec![V42_S_KEEPALIVE, nr, 0, 0])
}

/// Maximum retransmission attempts (`N400`) before dropping a permanently unreachable frame.
const V42_MAX_RETRIES: u8 = 5;
/// Reorder buffer capacity (matches 8-bit SACK bitmap).
const V42_REORDER_SLOTS: usize = 8;

// ============================================================================
// V.42bis-Style Fast Sliding-Window LZ77 Codec (Zero External Dependencies)
// ============================================================================

const LZ_WINDOW: usize = 1024;
const LZ_MIN_MATCH: usize = 3;
const LZ_MAX_MATCH: usize = 34; // 5 bits (0..31) + 3
const LZ_HASH_BITS: usize = 10;
const LZ_HASH_SIZE: usize = 1 << LZ_HASH_BITS;

#[inline]
fn lz_hash3(b0: u8, b1: u8, b2: u8) -> usize {
    let v = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
    ((v.wrapping_mul(0x9E37_79B1)) >> (32 - LZ_HASH_BITS)) as usize
}

/// Compress `input` using a 1024-byte sliding-window LZ77 token stream (`2-byte` orig_len header).
///
/// Token encoding:
/// - `ctrl < 0x80`: literal run of `(ctrl + 1)` verbatim bytes (`1..=128`).
/// - `ctrl >= 0x80`: 2-byte match `[ctrl, off_lo]` where:
///   - `match_len = ((ctrl & 0x7C) >> 2) + 3` (`3..=34` bytes)
///   - `offset = (((ctrl & 0x03) << 8) | off_lo) + 1` (`1..=1024` bytes back)
pub fn v42bis_compress(input: &[u8]) -> Vec<u8> {
    let len = input.len();
    let mut out = Vec::with_capacity(len + 8);
    out.extend_from_slice(&(len as u16).to_be_bytes());
    if len == 0 {
        return out;
    }

    let mut head = [u16::MAX; LZ_HASH_SIZE];
    let mut lit_start = 0usize;
    let mut pos = 0usize;

    let flush_literals = |out: &mut Vec<u8>, src: &[u8]| {
        let mut i = 0;
        while i < src.len() {
            let chunk = (src.len() - i).min(128);
            out.push((chunk - 1) as u8);
            out.extend_from_slice(&src[i..i + chunk]);
            i += chunk;
        }
    };

    while pos < len {
        let mut best_len = 0usize;
        let mut best_off = 0usize;

        if pos + LZ_MIN_MATCH <= len {
            let h = lz_hash3(input[pos], input[pos + 1], input[pos + 2]);
            let prev = head[h];
            head[h] = pos as u16;

            // Check 1-byte RLE run directly (common in IP/ICMP zero padding) AND hash chain match.
            let candidates = [
                if pos > 0 { Some(pos - 1) } else { None },
                if prev != u16::MAX {
                    Some(prev as usize)
                } else {
                    None
                },
            ];

            for cand in candidates.into_iter().flatten() {
                let off = pos.saturating_sub(cand);
                if off == 0 || off > LZ_WINDOW {
                    continue;
                }
                let max_l = (len - pos).min(LZ_MAX_MATCH);
                let mut m = 0usize;
                while m < max_l && input[cand + m] == input[pos + m] {
                    m += 1;
                }
                if m >= LZ_MIN_MATCH && m > best_len {
                    best_len = m;
                    best_off = off;
                }
            }
        }

        if best_len >= LZ_MIN_MATCH {
            if pos > lit_start {
                flush_literals(&mut out, &input[lit_start..pos]);
            }
            let len_code = (best_len - LZ_MIN_MATCH) as u8; // 0..=31
            let off_enc = best_off - 1; // 0..=1023
            let ctrl = 0x80 | (len_code << 2) | (((off_enc >> 8) & 0x03) as u8);
            let off_lo = (off_enc & 0xFF) as u8;
            out.push(ctrl);
            out.push(off_lo);

            // Insert intermediate positions into hash table for denser subsequent matches.
            let end = pos + best_len;
            let mut p = pos + 1;
            while p < end && p + LZ_MIN_MATCH <= len {
                let h = lz_hash3(input[p], input[p + 1], input[p + 2]);
                head[h] = p as u16;
                p += 1;
            }
            pos = end;
            lit_start = pos;
        } else {
            pos += 1;
        }
    }

    if lit_start < len {
        flush_literals(&mut out, &input[lit_start..len]);
    }
    out
}

/// Decompress a stream produced by [`v42bis_compress`]. Returns `None` if corrupted or oversized.
pub fn v42bis_decompress(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 2 {
        return None;
    }
    let orig_len = u16::from_be_bytes([data[0], data[1]]) as usize;
    if orig_len > MAX_FRAME_PAYLOAD {
        return None;
    }
    let mut out = Vec::with_capacity(orig_len);
    let mut idx = 2usize;

    while idx < data.len() {
        let ctrl = data[idx];
        idx += 1;
        if (ctrl & 0x80) == 0 {
            let run = (ctrl as usize) + 1;
            if idx + run > data.len() || out.len() + run > orig_len {
                return None;
            }
            out.extend_from_slice(&data[idx..idx + run]);
            idx += run;
        } else {
            if idx >= data.len() {
                return None;
            }
            let off_lo = data[idx] as usize;
            idx += 1;
            let match_len = (((ctrl & 0x7C) >> 2) as usize) + LZ_MIN_MATCH;
            let offset = ((((ctrl & 0x03) as usize) << 8) | off_lo) + 1;
            if offset > out.len() || out.len() + match_len > orig_len {
                return None;
            }
            let start = out.len() - offset;
            for i in 0..match_len {
                let b = out[start + i];
                out.push(b);
            }
        }
    }

    if out.len() == orig_len {
        Some(out)
    } else {
        None
    }
}

/// Attempt V.42bis compression with automatic transparent fallback (zero expansion on random data).
pub fn v42bis_try_compress(input: &[u8], enabled: bool) -> (Vec<u8>, bool) {
    if !enabled || input.len() < 12 {
        return (input.to_vec(), false);
    }
    let comp = v42bis_compress(input);
    if comp.len() < input.len() {
        (comp, true)
    } else {
        (input.to_vec(), false)
    }
}

// ============================================================================
// ITU-T V.42 (LAPM-Style) Sliding-Window ARQ State Machine
// ============================================================================

/// Decoded inner packet ready for delivery to `utun` / telemetry.
#[derive(Clone, Debug)]
pub struct V42DeliveredPacket {
    pub inner_flags: u8,
    pub payload: Vec<u8>,
    pub raw_len: usize,
    pub wire_len: usize,
    pub compressed: bool,
    #[allow(dead_code)]
    pub seq: u8,
}

/// Outbound wire frame emitted by [`V42Link`] for immediate physical modulation.
#[derive(Clone, Debug)]
pub struct V42WireFrame {
    pub flags: u8,
    pub payload: Vec<u8>,
    /// Sequence number for I-frames (`None` for supervisory S-frames), used by `tx_worker`
    /// to stamp the exact physical wire-completion instant (`T401` starts after audio finishes).
    pub seq: Option<u8>,
    #[allow(dead_code)]
    pub is_retransmit: bool,
    #[allow(dead_code)]
    pub is_supervisory: bool,
    pub raw_len: usize,
    pub compressed: bool,
}

/// Summary returned by [`V42Link::on_rx_frame`].
#[derive(Default, Debug)]
pub struct V42RxOutcome {
    pub delivered: Vec<V42DeliveredPacket>,
    pub acked_frames: u64,
    pub dup_dropped: bool,
    pub is_supervisory: bool,
    pub s_summary: Option<String>,
    pub peer_disconnected: bool,
    pub peer_keepalive: bool,
}

struct InFlightFrame {
    seq: u8,
    inner_flags: u8,
    wire_body: Vec<u8>,
    compressed: bool,
    raw_len: usize,
    last_sent: Instant,
    retries: u8,
    sacked: bool,
    needs_fast_retx: bool,
}

/// Thread-shared per-node V.42 LAPM ARQ & V.42bis link state.
pub struct V42Link {
    pub compression_enabled: bool,
    window_size: usize,
    t401: Duration,
    ack_delay: Duration,
    min_rej_interval: Duration,
    tx_next_seq: u8,
    in_flight: VecDeque<InFlightFrame>,
    rx_expected_nr: u8,
    rx_reorder: [Option<V42DeliveredPacket>; V42_REORDER_SLOTS],
    ack_pending_since: Option<Instant>,
    rej_pending: bool,
    last_rej_sent: Option<Instant>,
    pub total_retransmits: u64,
    pub total_acked: u64,
    pub total_dropped: u64,
}

impl V42Link {
    /// Construct a new V.42 link calibrated to the physical modem bitrate, MTU, & duplex mode.
    pub fn new(
        bitrate_bps: u32,
        mtu_bytes: u16,
        half_duplex: bool,
        echo_blank_ms: u32,
        v42bis: bool,
    ) -> Self {
        let bps = bitrate_bps.max(300) as u64;
        let mtu = (mtu_bytes as u64).clamp(256, 1500);
        // Window = 1 (Stop-and-Wait) on half-duplex or low-rate <= 1200 bps links; 4 on faster full-duplex.
        let window_size = if half_duplex || bps <= 1200 { 1 } else { 4 };

        // `tx_worker` stamps `last_sent` at the estimated wire-completion instant (`wire_done_at`),
        // so `T401` measures post-TX-completion ACK wait (per ITU-T V.42 §8.6.2):
        //   - Worst-case peer reverse-channel MTU frame already in progress
        //   - Standalone S-frame ACK airtime (including physical preamble/sync/training)
        //   - Delayed ACK window + OS audio / scheduling safety margin
        let phy_overhead_ms: u64 = if bps <= 300 {
            280
        } else if bps <= 1200 {
            110
        } else if bps <= 2400 {
            130
        } else {
            50
        };
        let peer_frame_ms = ((mtu + 16) * 8 * 1000) / bps + phy_overhead_ms;
        let ack_ms = (16 * 8 * 1000) / bps + phy_overhead_ms;
        let ack_delay_ms = if half_duplex {
            120
        } else if bps >= 16_000 {
            20
        } else {
            40
        };
        let t401_ms = if half_duplex {
            (peer_frame_ms + ack_ms + (echo_blank_ms as u64) * 2 + 650).clamp(600, 30_000)
        } else {
            ((peer_frame_ms * 3) / 2 + ack_ms + ack_delay_ms + 380).clamp(420, 30_000)
        };
        let min_rej_ms = (t401_ms / 2).clamp(180, 1800);

        Self {
            compression_enabled: v42bis,
            window_size,
            t401: Duration::from_millis(t401_ms),
            ack_delay: Duration::from_millis(ack_delay_ms),
            min_rej_interval: Duration::from_millis(min_rej_ms),
            tx_next_seq: 0,
            in_flight: VecDeque::with_capacity(8),
            rx_expected_nr: 0,
            rx_reorder: std::array::from_fn(|_| None),
            ack_pending_since: None,
            rej_pending: false,
            last_rej_sent: None,
            total_retransmits: 0,
            total_acked: 0,
            total_dropped: 0,
        }
    }

    /// Record the estimated instant when the final audio sample of `seq` finishes leaving the DAC.
    /// Ensures `T401` strictly starts after physical transmission completes (zero TX-FIFO false timeouts).
    pub fn mark_frame_transmitted(&mut self, seq: u8, wire_done_at: Instant) {
        if let Some(f) = self.in_flight.iter_mut().find(|f| f.seq == seq) {
            f.last_sent = wire_done_at;
        }
    }

    #[inline]
    pub fn can_send_new(&self) -> bool {
        self.in_flight.len() < self.window_size
    }

    /// True when there are no unacked frames in flight and no pending supervisory ACK/REJ timers.
    #[inline]
    pub fn is_quiescent(&self) -> bool {
        self.in_flight.is_empty() && self.ack_pending_since.is_none() && !self.rej_pending
    }

    #[inline]
    #[allow(dead_code)]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    /// Next expected receive sequence number `N(R)` for building keepalive/supervisory frames.
    #[inline]
    #[allow(dead_code)]
    pub fn rx_expected_nr(&self) -> u8 {
        self.rx_expected_nr
    }

    /// Build the 8-bit selective-ACK bitmap for sequences `rx_expected_nr + 1 ..= rx_expected_nr + 8`.
    fn sack_bitmap(&self) -> u8 {
        let mut mask = 0u8;
        for (i, slot) in self.rx_reorder.iter().enumerate() {
            if slot.is_some() {
                mask |= 1u8 << i;
            }
        }
        mask
    }

    /// Encode a new outbound packet into a V.42 I-frame, optionally compressing via V.42bis,
    /// piggybacking the latest `N(R)`, and queuing it in the ARQ retransmission window.
    pub fn enqueue_new_i_frame(
        &mut self,
        inner_flags: u8,
        raw_payload: &[u8],
        now: Instant,
    ) -> V42WireFrame {
        let seq = self.tx_next_seq;
        self.tx_next_seq = self.tx_next_seq.wrapping_add(1);

        let (wire_body, compressed) = v42bis_try_compress(raw_payload, self.compression_enabled);
        let frame = self.build_i_wire_frame(
            seq,
            inner_flags,
            &wire_body,
            compressed,
            raw_payload.len(),
            false,
        );
        // Sending an I-frame piggybacks `rx_expected_nr` and optional `REJ_HINT`, satisfying pending ACKs!
        self.ack_pending_since = None;
        if self.rej_pending {
            self.rej_pending = false;
            self.last_rej_sent = Some(now);
        }

        self.in_flight.push_back(InFlightFrame {
            seq,
            inner_flags,
            wire_body,
            compressed,
            raw_len: raw_payload.len(),
            last_sent: now,
            retries: 0,
            sacked: false,
            needs_fast_retx: false,
        });
        frame
    }

    fn build_i_wire_frame(
        &self,
        seq: u8,
        inner_flags: u8,
        wire_body: &[u8],
        compressed: bool,
        raw_len: usize,
        is_retransmit: bool,
    ) -> V42WireFrame {
        let mut ctrl = V42_CTRL_ACK_VALID;
        if compressed {
            ctrl |= V42_CTRL_COMPRESSED;
        }
        if self.rej_pending {
            ctrl |= V42_CTRL_REJ_HINT;
        }
        let mut payload = Vec::with_capacity(V42_I_HDR_LEN + wire_body.len());
        payload.push(seq);
        payload.push(self.rx_expected_nr);
        payload.push(ctrl);
        payload.push(inner_flags);
        payload.extend_from_slice(wire_body);

        V42WireFrame {
            flags: FLAG_V42_I,
            payload,
            seq: Some(seq),
            is_retransmit,
            is_supervisory: false,
            raw_len,
            compressed,
        }
    }

    /// Check if any unacknowledged in-flight frame needs immediate fast-retransmit (`REJ`) or `T401`
    /// timeout retransmission. Drops entries exceeding `V42_MAX_RETRIES`.
    pub fn poll_retransmit(&mut self, now: Instant) -> Option<V42WireFrame> {
        // Drop any head entries that exhausted max retries so the window cannot stall forever.
        while let Some(front) = self.in_flight.front() {
            if front.retries >= V42_MAX_RETRIES
                && now.saturating_duration_since(front.last_sent) >= self.t401
            {
                self.in_flight.pop_front();
                self.total_dropped += 1;
            } else {
                break;
            }
        }

        // First priority: explicit `REJ`-triggered fast retransmit.
        // Second priority: oldest non-SACKed frame whose `T401` timer expired after wire completion.
        let mut target_idx: Option<usize> = None;
        for (idx, f) in self.in_flight.iter().enumerate() {
            if f.needs_fast_retx && !f.sacked {
                target_idx = Some(idx);
                break;
            }
        }
        if target_idx.is_none() {
            for (idx, f) in self.in_flight.iter().enumerate() {
                if !f.sacked && now.saturating_duration_since(f.last_sent) >= self.t401 {
                    target_idx = Some(idx);
                    break;
                }
            }
        }

        let idx = target_idx?;
        let nr = self.rx_expected_nr;
        let rej_hint = self.rej_pending;
        let f = &mut self.in_flight[idx];
        let seq = f.seq;
        f.last_sent = now;
        f.retries = f.retries.saturating_add(1);
        f.needs_fast_retx = false;
        self.total_retransmits += 1;

        let mut ctrl = V42_CTRL_ACK_VALID;
        if f.compressed {
            ctrl |= V42_CTRL_COMPRESSED;
        }
        if rej_hint {
            ctrl |= V42_CTRL_REJ_HINT;
        }
        let mut payload = Vec::with_capacity(V42_I_HDR_LEN + f.wire_body.len());
        payload.push(seq);
        payload.push(nr);
        payload.push(ctrl);
        payload.push(f.inner_flags);
        payload.extend_from_slice(&f.wire_body);

        let wf = V42WireFrame {
            flags: FLAG_V42_I,
            payload,
            seq: Some(seq),
            is_retransmit: true,
            is_supervisory: false,
            raw_len: f.raw_len,
            compressed: f.compressed,
        };
        self.ack_pending_since = None;
        if self.rej_pending {
            self.rej_pending = false;
            self.last_rej_sent = Some(now);
        }
        Some(wf)
    }

    /// Check if a standalone 4-byte `REJ` or `RR` supervisory frame should be transmitted now.
    pub fn poll_supervisory(&mut self, now: Instant) -> Option<V42WireFrame> {
        if self.rej_pending {
            let can_send = self
                .last_rej_sent
                .map(|t| now.duration_since(t) >= self.min_rej_interval)
                .unwrap_or(true);
            if can_send {
                self.rej_pending = false;
                self.ack_pending_since = None;
                self.last_rej_sent = Some(now);
                return Some(V42WireFrame {
                    flags: FLAG_V42_S,
                    payload: vec![V42_S_REJ, self.rx_expected_nr, self.sack_bitmap(), 0],
                    seq: None,
                    is_retransmit: false,
                    is_supervisory: true,
                    raw_len: V42_S_LEN,
                    compressed: false,
                });
            }
        }

        if let Some(since) = self.ack_pending_since {
            if now.duration_since(since) >= self.ack_delay {
                self.ack_pending_since = None;
                return Some(V42WireFrame {
                    flags: FLAG_V42_S,
                    payload: vec![V42_S_RR, self.rx_expected_nr, self.sack_bitmap(), 0],
                    seq: None,
                    is_retransmit: false,
                    is_supervisory: true,
                    raw_len: V42_S_LEN,
                    compressed: false,
                });
            }
        }
        None
    }

    /// Process a received valid V.42 `I`-frame (`FLAG_V42_I`) or `S`-frame (`FLAG_V42_S`).
    pub fn on_rx_frame(&mut self, flags: u8, payload: &[u8], now: Instant) -> V42RxOutcome {
        let mut outcome = V42RxOutcome::default();

        if flags == FLAG_V42_S {
            outcome.is_supervisory = true;
            if payload.len() < V42_S_LEN {
                return outcome;
            }
            let s_type = payload[0];
            let nr = payload[1];
            let sack = payload[2];
            match s_type {
                V42_S_DISC => {
                    outcome.peer_disconnected = true;
                    outcome.s_summary = Some("V.42 DISC (remote hangup)".to_string());
                }
                V42_S_KEEPALIVE => {
                    outcome.peer_keepalive = true;
                    outcome.acked_frames = self.process_ack(nr, sack, false, now);
                    outcome.s_summary = Some(format!("V.42 KEEPALIVE N(R)={}", nr));
                }
                V42_S_RR => {
                    outcome.acked_frames = self.process_ack(nr, sack, false, now);
                    outcome.s_summary = Some(format!("V.42 RR N(R)={}", nr));
                }
                V42_S_REJ => {
                    outcome.acked_frames = self.process_ack(nr, sack, true, now);
                    outcome.s_summary = Some(format!("V.42 REJ N(R)={} (fast retx)", nr));
                }
                _ => {
                    outcome.acked_frames = self.process_ack(nr, sack, false, now);
                    outcome.s_summary = Some(format!("V.42 S({}) N(R)={}", s_type, nr));
                }
            }
            return outcome;
        }

        if flags != FLAG_V42_I || payload.len() < V42_I_HDR_LEN {
            return outcome;
        }

        let seq = payload[0];
        let nr = payload[1];
        let ctrl = payload[2];
        let inner_flags = payload[3];
        let wire_body = &payload[V42_I_HDR_LEN..];
        let compressed = (ctrl & V42_CTRL_COMPRESSED) != 0;

        if (ctrl & V42_CTRL_ACK_VALID) != 0 {
            outcome.acked_frames =
                self.process_ack(nr, 0, (ctrl & V42_CTRL_REJ_HINT) != 0, now);
        }

        let decoded = if compressed {
            match v42bis_decompress(wire_body) {
                Some(v) => v,
                None => {
                    // Corrupt compressed body -> request retransmit.
                    self.rej_pending = true;
                    return outcome;
                }
            }
        } else {
            wire_body.to_vec()
        };

        let pkt = V42DeliveredPacket {
            inner_flags,
            raw_len: decoded.len(),
            wire_len: wire_body.len(),
            payload: decoded,
            compressed,
            seq,
        };

        // Always acknowledge receipt (either in-order, out-of-order SACK, or duplicate re-ACK).
        if self.ack_pending_since.is_none() {
            self.ack_pending_since = Some(now);
        }

        let ahead = seq.wrapping_sub(self.rx_expected_nr);
        if ahead == 0 {
            // In-order packet! Deliver immediately + flush any contiguous buffered reorder slots.
            outcome.delivered.push(pkt);
            self.rx_expected_nr = self.rx_expected_nr.wrapping_add(1);
            loop {
                let next_slot = self.rx_reorder[0].take();
                // Shift reorder slots left by 1 because `rx_expected_nr` just incremented.
                for i in 0..(V42_REORDER_SLOTS - 1) {
                    self.rx_reorder[i] = self.rx_reorder[i + 1].take();
                }
                self.rx_reorder[V42_REORDER_SLOTS - 1] = None;
                if let Some(buffered) = next_slot {
                    outcome.delivered.push(buffered);
                    self.rx_expected_nr = self.rx_expected_nr.wrapping_add(1);
                } else {
                    break;
                }
            }
        } else if (ahead as usize) <= V42_REORDER_SLOTS {
            // Out-of-order future packet inside reorder window: buffer & trigger immediate `REJ`!
            let slot_idx = (ahead as usize) - 1;
            if self.rx_reorder[slot_idx].is_none() {
                self.rx_reorder[slot_idx] = Some(pkt);
            } else {
                outcome.dup_dropped = true;
            }
            self.rej_pending = true;
        } else {
            // Duplicate old packet (e.g. previous ACK was lost): suppress duplicate, re-ACK promptly.
            outcome.dup_dropped = true;
        }

        outcome
    }

    /// Notify V.42 receiver that a physical frame failed CRC-32 so it can emit an immediate `REJ`.
    pub fn on_rx_corrupt(&mut self) {
        self.rej_pending = true;
    }

    fn process_ack(&mut self, nr: u8, sack_mask: u8, is_rej: bool, now: Instant) -> u64 {
        let mut acked = 0u64;
        // Cumulatively acknowledge every in-flight frame strictly behind `nr` (mod 256).
        while let Some(front) = self.in_flight.front() {
            let diff = nr.wrapping_sub(front.seq);
            if diff > 0 && diff < 128 {
                self.in_flight.pop_front();
                acked += 1;
                self.total_acked += 1;
            } else {
                break;
            }
        }

        // Apply selective-ACK bits for `nr + 1 ..= nr + 8`.
        if sack_mask != 0 {
            for f in self.in_flight.iter_mut() {
                let d = f.seq.wrapping_sub(nr);
                if (1..=8).contains(&d) && (sack_mask & (1u8 << (d - 1))) != 0 {
                    f.sacked = true;
                }
            }
        }

        // On `REJ(nr)`, mark matching unacked frame for immediate fast retransmission (rate-limited
        // against wire completion so stale REJs arriving mid-retransmit never double-trigger).
        if is_rej {
            let min_gap = Duration::from_millis(30);
            for f in self.in_flight.iter_mut() {
                if f.seq == nr
                    && !f.sacked
                    && now.saturating_duration_since(f.last_sent) >= min_gap
                {
                    f.needs_fast_retx = true;
                    break;
                }
            }
        }

        acked
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::framing::FLAG_IPV4;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    #[test]
    fn v42bis_roundtrips_compressible_and_random_payloads_without_expansion() {
        // 1. Highly compressible HTML / text payload (>2x ratio).
        let html = b"<html><body><h1>MODEM-TUN 56K DIAL-UP</h1><p>Hello world! Hello world! Hello world! 00000000000000000000000000000000</p><p>Hello world! Hello world! Hello world!</p></body></html>";
        let (comp, used) = v42bis_try_compress(html, true);
        assert!(used, "HTML should compress cleanly");
        assert!(
            comp.len() * 2 < html.len(),
            "expected >2x compression on HTML, got {} -> {}",
            html.len(),
            comp.len()
        );
        let decomp = v42bis_decompress(&comp).expect("decompress failed");
        assert_eq!(decomp, html);

        // 2. All-zeros 576B payload (extreme RLE compression).
        let zeros = vec![0u8; 576];
        let (z_comp, z_used) = v42bis_try_compress(&zeros, true);
        assert!(z_used);
        assert!(z_comp.len() < 48, "zeros should compress <48B, got {}", z_comp.len());
        assert_eq!(v42bis_decompress(&z_comp).unwrap(), zeros);

        // 3. Incompressible cryptographic-like random bytes -> transparent fallback (zero expansion).
        let mut rng = StdRng::seed_from_u64(0x42B15);
        let mut random = vec![0u8; 576];
        rng.fill(&mut random[..]);
        let (r_out, r_used) = v42bis_try_compress(&random, true);
        assert!(!r_used, "random bytes should fall back to transparent mode");
        assert_eq!(r_out, random);

        // 4. Corrupted compressed stream safely rejected (no panic).
        let mut corrupt = comp.clone();
        corrupt[0] = 0xFF; // huge invalid length
        assert!(v42bis_decompress(&corrupt).is_none());
    }

    #[test]
    fn v42_arq_recovers_corrupted_frame_via_rej_and_delivers_in_order_without_duplicates() {
        let mut a = V42Link::new(60_000, 576, false, 0, true);
        let mut b = V42Link::new(60_000, 576, false, 0, true);
        let t0 = Instant::now();

        let p0 = b"Packet #0: GET /index.html HTTP/1.1\r\nHost: 10.66.1.1\r\n\r\n".to_vec();
        let p1 = b"Packet #1: Second frame sent in sliding window!".to_vec();

        // A sends seq=0 and seq=1 back-to-back.
        let f0 = a.enqueue_new_i_frame(FLAG_IPV4, &p0, t0);
        let f1 = a.enqueue_new_i_frame(FLAG_IPV4, &p1, t0);
        assert_eq!(a.in_flight_count(), 2);

        // Suppose f0 is corrupted on the audio channel (`CRC-ERR`), while f1 arrives intact!
        b.on_rx_corrupt();
        let out_f1 = b.on_rx_frame(f1.flags, &f1.payload, t0 + Duration::from_millis(50));
        assert!(
            out_f1.delivered.is_empty(),
            "out-of-order seq=1 must be buffered until seq=0 arrives"
        );

        // B immediately generates a REJ(N(R)=0, SACK=0x01) supervisory frame!
        let rej = b
            .poll_supervisory(t0 + Duration::from_millis(60))
            .expect("B should emit immediate REJ");
        assert_eq!(rej.flags, FLAG_V42_S);
        assert_eq!(rej.payload[0], V42_S_REJ);
        assert_eq!(rej.payload[1], 0);
        assert_eq!(rej.payload[2], 0x01, "SACK bit 0 should mark seq=1 received");

        // A receives REJ and immediately retransmits ONLY seq=0 (seq=1 is SACKed)!
        let t_rej = t0 + Duration::from_millis(200);
        a.on_rx_frame(rej.flags, &rej.payload, t_rej);
        let retx = a
            .poll_retransmit(t_rej)
            .expect("A should fast-retransmit seq=0 immediately");
        assert!(retx.is_retransmit);
        assert_eq!(retx.payload[0], 0);
        assert_eq!(a.total_retransmits, 1);

        // B receives retransmitted seq=0 -> delivers BOTH p0 AND buffered p1 in exact order!
        let out_retx = b.on_rx_frame(retx.flags, &retx.payload, t_rej + Duration::from_millis(20));
        assert_eq!(out_retx.delivered.len(), 2);
        assert_eq!(out_retx.delivered[0].payload, p0);
        assert_eq!(out_retx.delivered[1].payload, p1);

        // B sends RR(N(R)=2), clearing A's entire window; duplicate f0 is suppressed cleanly.
        let rr = b
            .poll_supervisory(t_rej + Duration::from_millis(60))
            .expect("B should emit RR ACK");
        assert_eq!(rr.payload[0], V42_S_RR);
        assert_eq!(rr.payload[1], 2);
        a.on_rx_frame(rr.flags, &rr.payload, t_rej + Duration::from_millis(70));
        assert_eq!(a.in_flight_count(), 0);

        let dup = b.on_rx_frame(f0.flags, &f0.payload, t_rej + Duration::from_millis(80));
        assert!(dup.delivered.is_empty());
        assert!(dup.dup_dropped);
    }

    #[test]
    fn v42_disc_and_keepalive_supervisory_frames_roundtrip() {
        let mut a = V42Link::new(9600, 576, false, 0, true);
        let mut b = V42Link::new(9600, 576, false, 0, true);
        let t0 = Instant::now();

        // A sends seq=0 to B so B advances rx_expected_nr to 1.
        let f0 = a.enqueue_new_i_frame(FLAG_IPV4, b"Hello keepalive!", t0);
        let rx0 = b.on_rx_frame(f0.flags, &f0.payload, t0 + Duration::from_millis(20));
        assert_eq!(rx0.delivered.len(), 1);
        assert!(!rx0.peer_disconnected);
        assert!(!rx0.peer_keepalive);
        assert_eq!(b.rx_expected_nr(), 1);

        // B builds and transmits a KEEPALIVE carrying N(R)=1; A acknowledges seq=0 and flags peer_keepalive.
        let (ka_flags, ka_payload) = build_keepalive_frame(b.rx_expected_nr());
        assert_eq!(ka_flags, FLAG_V42_S);
        assert_eq!(ka_payload.len(), V42_S_LEN);
        assert_eq!(ka_payload[0], V42_S_KEEPALIVE);
        assert_eq!(ka_payload[1], 1);

        let ka_out = a.on_rx_frame(ka_flags, &ka_payload, t0 + Duration::from_millis(60));
        assert!(ka_out.is_supervisory);
        assert!(ka_out.peer_keepalive);
        assert!(!ka_out.peer_disconnected);
        assert_eq!(ka_out.acked_frames, 1);
        assert_eq!(a.in_flight_count(), 0);

        // A sends another in-flight frame, then B sends DISC -> A must detect peer_disconnected cleanly
        // without falsely acknowledging A's unacked frame.
        let _f1 = a.enqueue_new_i_frame(FLAG_IPV4, b"Still in flight", t0 + Duration::from_millis(70));
        let (disc_flags, disc_payload) = build_disc_frame();
        assert_eq!(disc_flags, FLAG_V42_S);
        assert_eq!(disc_payload.len(), V42_S_LEN);
        assert_eq!(disc_payload[0], V42_S_DISC);

        let disc_out = a.on_rx_frame(disc_flags, &disc_payload, t0 + Duration::from_millis(100));
        assert!(disc_out.is_supervisory);
        assert!(disc_out.peer_disconnected);
        assert!(!disc_out.peer_keepalive);
        assert_eq!(disc_out.acked_frames, 0);
        assert_eq!(a.in_flight_count(), 1);
    }
}
