//! Pure-Rust real-time 48 kHz UDP PCM / 8 kHz G.711 mu-law audio transport.
//!
//! Enables soundcard-less two-machine `Node` links and multi-process headless testing over
//! standard `std::net::UdpSocket` with a lightweight 8-byte header and fixed-latency
//! jitter-buffered playout.

use std::collections::BTreeMap;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ringbuf::traits::Consumer;

use crate::audio::wav_recorder::WavTap;
use crate::audio::{
    allocate_ring_pairs, g711_ulaw_decode, g711_ulaw_encode, AudioEndpoints, DcBlocker,
    Decimator48To8, Interpolator8To48, LiveAudioParams, RxOverrunTracker, SoftAgc,
    TxUnderrunDetector,
};
use crate::config::DuplexMode;
use crate::dsp::aec::{AcousticEchoCanceller, AecConfig, AecControl};

/// 2-byte packet magic identifying `modem-tun` UDP audio frames.
const PKT_MAGIC: [u8; 2] = *b"MU";
const PKT_HDR_LEN: usize = 8;
/// Packet flag: payload carries 8 kHz ITU-T G.711 mu-law bytes (6:1 decimated from 48 kHz).
const FLAG_G711: u8 = 0x01;
/// Packet flag: payload carries interleaved 2-channel stereo frames (otherwise 1-channel mono).
const FLAG_STEREO: u8 = 0x02;

/// 5 ms frame size at 48 kHz (`<= 968 B` stereo s16le including header).
const BLOCK_48K: usize = 240;
/// 5 ms frame size at 8 kHz (`<= 88 B` stereo G.711 mu-law including header).
const BLOCK_8K: usize = 40;
/// Target jitter cushion (`10 * 5 ms = 50 ms`) to absorb OS/VM timer coalescing without frame drops.
const JITTER_TARGET_FRAMES: usize = 10;
/// Maximum time to wait for initial jitter priming before starting playout (`55 ms`).
const JITTER_PRIME_TIMEOUT: Duration = Duration::from_millis(55);
/// Hard jitter queue upper bound (`64 * 5 ms = 320 ms`).
const JITTER_MAX_FRAMES: usize = 64;
/// Silence-aware backlog trim threshold (`40 * 5 ms = 200 ms`) to absorb host clock skew safely.
const JITTER_TRIM_THRESHOLD: usize = 40;
/// Maximum UDP packet payload size (`8 + 240 * 2 * 2 = 968 bytes`).
const MAX_UDP_PKT_LEN: usize = PKT_HDR_LEN + BLOCK_48K * 4;

enum RxPayload {
    Pcm48k {
        stereo: bool,
        channels: Box<([f32; BLOCK_48K], [f32; BLOCK_48K])>,
    },
    G711 {
        stereo: bool,
        ch0: [u8; BLOCK_8K],
        ch1: [u8; BLOCK_8K],
    },
}

impl RxPayload {
    /// True when this 5 ms frame carries only near-silence (`peak < 2e-3`), making it safe to
    /// drop during clock-skew trimming without slicing an active FSK/QAM/OFDM modem frame.
    fn is_near_silent(&self) -> bool {
        const SILENCE_THRESH: f32 = 2e-3;
        match self {
            RxPayload::Pcm48k { stereo, channels } => {
                let (ch0, ch1) = &**channels;
                ch0.iter().all(|&s| s.abs() < SILENCE_THRESH)
                    && (!*stereo || ch1.iter().all(|&s| s.abs() < SILENCE_THRESH))
            }
            RxPayload::G711 { stereo, ch0, ch1 } => {
                ch0.iter().all(|&c| g711_ulaw_decode(c).abs() < SILENCE_THRESH)
                    && (!*stereo
                        || ch1
                            .iter()
                            .all(|&c| g711_ulaw_decode(c).abs() < SILENCE_THRESH))
            }
        }
    }
}

struct JitterBuffer {
    primed: bool,
    next_seq: u64,
    first_arrival: Option<Instant>,
    consecutive_misses: u32,
    frames: BTreeMap<u64, RxPayload>,
}

impl JitterBuffer {
    fn new() -> Self {
        Self {
            primed: false,
            next_seq: 0,
            first_arrival: None,
            consecutive_misses: 0,
            frames: BTreeMap::new(),
        }
    }

    fn reset_with(&mut self, seq32: u32, payload: RxPayload) {
        self.frames.clear();
        self.primed = false;
        self.consecutive_misses = 0;
        self.next_seq = (1u64 << 32) + seq32 as u64;
        self.first_arrival = Some(Instant::now());
        self.frames.insert(self.next_seq, payload);
    }

    fn insert(&mut self, seq32: u32, payload: RxPayload) {
        if !self.primed {
            if self.frames.is_empty() {
                self.reset_with(seq32, payload);
                return;
            }
            let delta = seq32.wrapping_sub(self.next_seq as u32) as i32;
            if delta.abs() > 200 {
                self.reset_with(seq32, payload);
                return;
            }
            let key = (self.next_seq as i64 + delta as i64) as u64;
            self.frames.insert(key, payload);
            if key < self.next_seq {
                self.next_seq = key;
            }
        } else {
            let delta = seq32.wrapping_sub(self.next_seq as u32) as i32;
            if delta.abs() > 200 {
                self.reset_with(seq32, payload);
                return;
            }
            if delta < 0 {
                // Late or duplicate packet.
                return;
            }
            let key = self.next_seq + delta as u64;
            self.frames.insert(key, payload);
        }

        while self.frames.len() > JITTER_MAX_FRAMES {
            if let Some((&oldest, _)) = self.frames.iter().next() {
                self.frames.remove(&oldest);
                if oldest >= self.next_seq {
                    self.next_seq = oldest + 1;
                }
            } else {
                break;
            }
        }
    }

    fn pop_next(&mut self) -> Option<RxPayload> {
        if !self.primed {
            let ready_count = self.frames.len() >= JITTER_TARGET_FRAMES;
            let ready_timeout = !self.frames.is_empty()
                && self
                    .first_arrival
                    .is_some_and(|t| t.elapsed() >= JITTER_PRIME_TIMEOUT);
            if ready_count || ready_timeout {
                self.primed = true;
                if let Some(&first_key) = self.frames.keys().next() {
                    self.next_seq = first_key;
                }
                self.consecutive_misses = 0;
            } else {
                return None;
            }
        }

        // Only trim excess backlog on near-silent frames (inter-packet gaps) so clock-skew
        // adjustment never slices an active modem carrier/frame mid-transmission.
        if self.frames.len() > JITTER_TRIM_THRESHOLD
            && self
                .frames
                .get(&self.next_seq)
                .is_some_and(RxPayload::is_near_silent)
        {
            self.frames.remove(&self.next_seq);
            self.next_seq += 1;
        }

        let item = self.frames.remove(&self.next_seq);
        self.next_seq += 1;
        if item.is_some() {
            self.consecutive_misses = 0;
        } else {
            self.consecutive_misses = self.consecutive_misses.saturating_add(1);
            if self.consecutive_misses > 40 {
                self.primed = false;
                self.frames.clear();
                self.first_arrival = None;
                self.consecutive_misses = 0;
            }
        }
        item
    }
}

/// Active UDP PCM / G.711 audio transport session; dropping cleanly stops worker threads.
pub struct UdpPcmSession {
    pub device_label: String,
    #[allow(dead_code)]
    pub local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl Drop for UdpPcmSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Start a real-time 48 kHz UDP PCM (or 8 kHz G.711 mu-law) audio transport.
pub fn start_udp_pcm(
    bind_addr: &str,
    peer_addr: &str,
    duplex: DuplexMode,
    is_loopback: bool,
    use_g711: bool,
    params: LiveAudioParams,
    wav_tap: Option<WavTap>,
) -> Result<(UdpPcmSession, AudioEndpoints), String> {
    let socket = UdpSocket::bind(bind_addr)
        .map_err(|e| format!("Failed to bind UDP audio socket on '{}': {}", bind_addr, e))?;
    let peer_sock = peer_addr
        .to_socket_addrs()
        .map_err(|e| format!("Failed to resolve UDP peer '{}': {}", peer_addr, e))?
        .next()
        .ok_or_else(|| format!("UDP peer '{}' resolved to no addresses", peer_addr))?;

    start_udp_pcm_with_socket(socket, peer_sock, duplex, is_loopback, use_g711, params, wav_tap)
}

pub(crate) fn start_udp_pcm_with_socket(
    socket: UdpSocket,
    peer_sock: SocketAddr,
    duplex: DuplexMode,
    is_loopback: bool,
    use_g711: bool,
    params: LiveAudioParams,
    wav_tap: Option<WavTap>,
) -> Result<(UdpPcmSession, AudioEndpoints), String> {
    let local_addr = socket
        .local_addr()
        .map_err(|e| format!("Failed to query UDP socket local address: {}", e))?;
    socket
        .set_read_timeout(Some(Duration::from_millis(25)))
        .map_err(|e| format!("Failed to set UDP read timeout: {}", e))?;
    let tx_socket = socket
        .try_clone()
        .map_err(|e| format!("Failed to clone UDP audio socket: {}", e))?;

    let (mut endpoints, mut tx0_c, mut tx1_c, mut rx0_p, mut rx1_p) = allocate_ring_pairs();
    let use_aec = duplex == DuplexMode::AecFullDuplexMono;
    let aec_caller_ctrl = if use_aec {
        let c = Arc::new(AecControl::new());
        endpoints.aec_caller = Some(c.clone());
        Some(c)
    } else {
        None
    };
    let aec_answerer_ctrl = if use_aec {
        let c = Arc::new(AecControl::new());
        endpoints.aec_answerer = Some(c.clone());
        Some(c)
    } else {
        None
    };

    let stop = Arc::new(AtomicBool::new(false));
    let jitter = Arc::new(Mutex::new(JitterBuffer::new()));

    // Thread 1: UDP datagram receiver pushing validated packets into the jitter buffer.
    let stop_rx = stop.clone();
    let jitter_rx = jitter.clone();
    let rx_thread = thread::Builder::new()
        .name("udp-pcm-rx".to_string())
        .spawn(move || {
            let mut pkt = [0u8; 1500];
            let inv_i16 = 1.0f32 / (i16::MAX as f32);
            while !stop_rx.load(Ordering::Relaxed) {
                let n = match socket.recv(&mut pkt) {
                    Ok(n) => n,
                    Err(ref e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => continue,
                };
                if n < PKT_HDR_LEN || pkt[0..2] != PKT_MAGIC {
                    continue;
                }
                let flags = pkt[2];
                let seq = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
                let is_g711 = (flags & FLAG_G711) != 0;
                let is_stereo = (flags & FLAG_STEREO) != 0;
                let payload_bytes = &pkt[PKT_HDR_LEN..n];

                let parsed = if is_g711 {
                    if is_stereo {
                        if payload_bytes.len() != BLOCK_8K * 2 {
                            continue;
                        }
                        let mut ch0 = [0u8; BLOCK_8K];
                        let mut ch1 = [0u8; BLOCK_8K];
                        for i in 0..BLOCK_8K {
                            ch0[i] = payload_bytes[i * 2];
                            ch1[i] = payload_bytes[i * 2 + 1];
                        }
                        RxPayload::G711 {
                            stereo: true,
                            ch0,
                            ch1,
                        }
                    } else {
                        if payload_bytes.len() != BLOCK_8K {
                            continue;
                        }
                        let mut ch0 = [0u8; BLOCK_8K];
                        ch0.copy_from_slice(payload_bytes);
                        RxPayload::G711 {
                            stereo: false,
                            ch0,
                            ch1: ch0,
                        }
                    }
                } else if is_stereo {
                    if payload_bytes.len() != BLOCK_48K * 4 {
                        continue;
                    }
                    let mut ch0 = [0.0f32; BLOCK_48K];
                    let mut ch1 = [0.0f32; BLOCK_48K];
                    for i in 0..BLOCK_48K {
                        let base = i * 4;
                        let s0 = i16::from_le_bytes([payload_bytes[base], payload_bytes[base + 1]]);
                        let s1 =
                            i16::from_le_bytes([payload_bytes[base + 2], payload_bytes[base + 3]]);
                        ch0[i] = (s0 as f32 * inv_i16).clamp(-1.0, 1.0);
                        ch1[i] = (s1 as f32 * inv_i16).clamp(-1.0, 1.0);
                    }
                    RxPayload::Pcm48k {
                        stereo: true,
                        channels: Box::new((ch0, ch1)),
                    }
                } else {
                    if payload_bytes.len() != BLOCK_48K * 2 {
                        continue;
                    }
                    let mut ch0 = [0.0f32; BLOCK_48K];
                    for (i, dst) in ch0.iter_mut().enumerate() {
                        let base = i * 2;
                        let s = i16::from_le_bytes([payload_bytes[base], payload_bytes[base + 1]]);
                        *dst = (s as f32 * inv_i16).clamp(-1.0, 1.0);
                    }
                    RxPayload::Pcm48k {
                        stereo: false,
                        channels: Box::new((ch0, ch0)),
                    }
                };

                if let Ok(mut jb) = jitter_rx.lock() {
                    jb.insert(seq, parsed);
                }
            }
        })
        .map_err(|e| format!("Failed to spawn UDP RX thread: {}", e))?;

    // Thread 2: 5 ms real-time paced TX sender + RX playout worker.
    let stop_io = stop.clone();
    let jitter_io = jitter;
    let is_mono = duplex.is_mono();
    let io_thread = thread::Builder::new()
        .name("udp-pcm-io".to_string())
        .spawn(move || {
            let mut tx_seq: u32 = 0;
            let mut tx_pkt = [0u8; MAX_UDP_PKT_LEN];
            let mut tx_det0 = TxUnderrunDetector::default();
            let mut tx_det1 = TxUnderrunDetector::default();
            let mut ov0 = RxOverrunTracker::new(is_loopback);
            let mut ov1 = RxOverrunTracker::new(is_loopback);
            let mut dc_rx0 = DcBlocker::new();
            let mut dc_rx1 = DcBlocker::new();
            let mut agc0 = SoftAgc::default();
            let mut agc1 = SoftAgc::default();
            let mut decim0 = Decimator48To8::new();
            let mut decim1 = Decimator48To8::new();
            let mut interp0 = Interpolator8To48::new();
            let mut interp1 = Interpolator8To48::new();
            let mut aec_caller = if use_aec {
                Some(AcousticEchoCanceller::new(AecConfig::default()))
            } else {
                None
            };
            let mut aec_answerer = if use_aec {
                Some(AcousticEchoCanceller::new(AecConfig::default()))
            } else {
                None
            };
            let mut aec_pub_tick: u32 = 0;

            let block_dur = Duration::from_micros(5_000);
            let mut next_tick = Instant::now();

            while !stop_io.load(Ordering::Relaxed) {
                let now = Instant::now();
                if now < next_tick {
                    thread::sleep(next_tick - now);
                }
                next_tick += block_dur;
                if next_tick + Duration::from_millis(120) < Instant::now() {
                    next_tick = Instant::now();
                }

                // 1. Pop 240 TX samples (5 ms at 48 kHz) and transmit UDP packet.
                let mut tx_s0 = [0.0f32; BLOCK_48K];
                let mut tx_s1 = [0.0f32; BLOCK_48K];
                for i in 0..BLOCK_48K {
                    tx_s0[i] = tx_det0.on_pop(tx0_c.try_pop(), &params).clamp(-1.0, 1.0);
                    tx_s1[i] = tx_det1.on_pop(tx1_c.try_pop(), &params).clamp(-1.0, 1.0);
                }

                let mut flags = 0u8;
                if use_g711 {
                    flags |= FLAG_G711;
                }
                if !is_mono {
                    flags |= FLAG_STEREO;
                }
                tx_pkt[0..2].copy_from_slice(&PKT_MAGIC);
                tx_pkt[2] = flags;
                tx_pkt[3] = 0;
                tx_pkt[4..8].copy_from_slice(&tx_seq.to_be_bytes());
                tx_seq = tx_seq.wrapping_add(1);

                let pkt_len = if use_g711 {
                    if !is_mono {
                        let mut out_idx = 0usize;
                        for i in 0..BLOCK_48K {
                            let d0 = decim0.push(tx_s0[i]);
                            let d1 = decim1.push(tx_s1[i]);
                            if let (Some(v0), Some(v1)) = (d0, d1) {
                                tx_pkt[PKT_HDR_LEN + out_idx * 2] = g711_ulaw_encode(v0);
                                tx_pkt[PKT_HDR_LEN + out_idx * 2 + 1] = g711_ulaw_encode(v1);
                                out_idx += 1;
                            }
                        }
                        PKT_HDR_LEN + BLOCK_8K * 2
                    } else {
                        let mut out_idx = 0usize;
                        for i in 0..BLOCK_48K {
                            let m = if is_loopback {
                                ((tx_s0[i] + tx_s1[i]) * 0.5).clamp(-1.0, 1.0)
                            } else {
                                (tx_s0[i] + tx_s1[i]).clamp(-1.0, 1.0)
                            };
                            if let Some(v) = decim0.push(m) {
                                tx_pkt[PKT_HDR_LEN + out_idx] = g711_ulaw_encode(v);
                                out_idx += 1;
                            }
                        }
                        PKT_HDR_LEN + BLOCK_8K
                    }
                } else if !is_mono {
                    for i in 0..BLOCK_48K {
                        let base = PKT_HDR_LEN + i * 4;
                        let i0 = (tx_s0[i] * i16::MAX as f32).round() as i16;
                        let i1 = (tx_s1[i] * i16::MAX as f32).round() as i16;
                        tx_pkt[base..base + 2].copy_from_slice(&i0.to_le_bytes());
                        tx_pkt[base + 2..base + 4].copy_from_slice(&i1.to_le_bytes());
                    }
                    PKT_HDR_LEN + BLOCK_48K * 4
                } else {
                    for i in 0..BLOCK_48K {
                        let base = PKT_HDR_LEN + i * 2;
                        let m = if is_loopback {
                            ((tx_s0[i] + tx_s1[i]) * 0.5).clamp(-1.0, 1.0)
                        } else {
                            (tx_s0[i] + tx_s1[i]).clamp(-1.0, 1.0)
                        };
                        let mi = (m * i16::MAX as f32).round() as i16;
                        tx_pkt[base..base + 2].copy_from_slice(&mi.to_le_bytes());
                    }
                    PKT_HDR_LEN + BLOCK_48K * 2
                };

                let _ = tx_socket.send_to(&tx_pkt[..pkt_len], peer_sock);

                // 2. Playout next 5 ms RX frame from jitter buffer (zero-fill on loss for clock continuity).
                let next_rx = jitter_io.lock().ok().and_then(|mut jb| jb.pop_next());
                let (rx_raw0, rx_raw1, pkt_stereo) = match next_rx {
                    Some(RxPayload::Pcm48k { stereo, channels }) => {
                        let (ch0, ch1) = *channels;
                        (ch0, ch1, stereo)
                    }
                    Some(RxPayload::G711 { stereo, ch0, ch1 }) => {
                        let mut out0 = [0.0f32; BLOCK_48K];
                        let mut out1 = [0.0f32; BLOCK_48K];
                        for k in 0..BLOCK_8K {
                            let s0 = g711_ulaw_decode(ch0[k]);
                            let blk0 = interp0.push(s0);
                            out0[k * 6..k * 6 + 6].copy_from_slice(&blk0);
                            if stereo {
                                let s1 = g711_ulaw_decode(ch1[k]);
                                let blk1 = interp1.push(s1);
                                out1[k * 6..k * 6 + 6].copy_from_slice(&blk1);
                            } else {
                                out1[k * 6..k * 6 + 6].copy_from_slice(&blk0);
                            }
                        }
                        (out0, out1, stereo)
                    }
                    None => {
                        if use_g711 {
                            let mut out0 = [0.0f32; BLOCK_48K];
                            let mut out1 = [0.0f32; BLOCK_48K];
                            for k in 0..BLOCK_8K {
                                let blk0 = interp0.push(0.0);
                                out0[k * 6..k * 6 + 6].copy_from_slice(&blk0);
                                if !is_mono {
                                    let blk1 = interp1.push(0.0);
                                    out1[k * 6..k * 6 + 6].copy_from_slice(&blk1);
                                } else {
                                    out1[k * 6..k * 6 + 6].copy_from_slice(&blk0);
                                }
                            }
                            (out0, out1, !is_mono)
                        } else {
                            ([0.0f32; BLOCK_48K], [0.0f32; BLOCK_48K], !is_mono)
                        }
                    }
                };

                if let (Some(ctrl), Some(dsp)) = (&aec_caller_ctrl, &mut aec_caller) {
                    match ctrl.take_cmd() {
                        AecControl::CMD_BEGIN_CAL => dsp.begin_calibration(),
                        AecControl::CMD_FINISH_TRAIN => {
                            dsp.finish_training();
                            ctrl.publish_metrics(&dsp.metrics());
                            ctrl.try_publish_ir(dsp.export_ir_preview(64));
                        }
                        _ => {}
                    }
                }
                if let (Some(ctrl), Some(dsp)) = (&aec_answerer_ctrl, &mut aec_answerer) {
                    match ctrl.take_cmd() {
                        AecControl::CMD_BEGIN_CAL => dsp.begin_calibration(),
                        AecControl::CMD_FINISH_TRAIN => {
                            dsp.finish_training();
                            ctrl.publish_metrics(&dsp.metrics());
                            ctrl.try_publish_ir(dsp.export_ir_preview(64));
                        }
                        _ => {}
                    }
                }

                let rx_gain = params.get_rx_gain();
                let rx_agc = params.get_rx_agc();
                let mut last_rms0 = 0.0f32;
                let mut last_rms1 = 0.0f32;
                let mut tap_ch0 = [0.0f32; BLOCK_48K];
                let mut tap_ch1 = [0.0f32; BLOCK_48K];

                for i in 0..BLOCK_48K {
                    let mut r0 = dc_rx0.process(rx_raw0[i]);
                    let mut r1 = if pkt_stereo {
                        dc_rx1.process(rx_raw1[i])
                    } else {
                        r0
                    };
                    if is_mono && pkt_stereo {
                        let m = if is_loopback {
                            (r0 + r1) * 0.5
                        } else {
                            (r0 + r1).clamp(-1.0, 1.0)
                        };
                        r0 = m;
                        r1 = m;
                    }

                    let (pre0, pre1) = if use_aec {
                        let c_ans = aec_answerer
                            .as_mut()
                            .map(|d| d.process_sample(tx_s1[i], r0))
                            .unwrap_or(r0);
                        let c_cal = aec_caller
                            .as_mut()
                            .map(|d| d.process_sample(tx_s0[i], r1))
                            .unwrap_or(r1);
                        (c_ans, c_cal)
                    } else {
                        (r0, r1)
                    };

                    let (out0, rms0) = agc0.process(pre0, rx_gain, rx_agc);
                    let (out1, rms1) = if is_mono && !use_aec {
                        (out0, rms0)
                    } else {
                        agc1.process(pre1, rx_gain, rx_agc)
                    };
                    last_rms0 = rms0;
                    last_rms1 = rms1;

                    ov0.push(&mut rx0_p, out0, &params);
                    ov1.push(&mut rx1_p, out1, &params);

                    if wav_tap.is_some() {
                        if is_loopback && !is_mono {
                            tap_ch0[i] = r0;
                            tap_ch1[i] = r1;
                        } else if !is_mono {
                            tap_ch0[i] = (tx_s0[i] + r0).clamp(-1.0, 1.0);
                            tap_ch1[i] = (tx_s1[i] + r1).clamp(-1.0, 1.0);
                        } else {
                            tap_ch0[i] = (tx_s0[i] + tx_s1[i]).clamp(-1.0, 1.0);
                            tap_ch1[i] = r0;
                        }
                    }
                }

                params.set_rx_rms(0, last_rms0);
                params.set_rx_rms(1, last_rms1);
                if let Some(ref tap) = wav_tap {
                    tap.push_stereo(&tap_ch0, &tap_ch1);
                }

                if use_aec {
                    aec_pub_tick = aec_pub_tick.wrapping_add(1);
                    if aec_pub_tick.is_multiple_of(20) {
                        let export_ir = aec_pub_tick.is_multiple_of(60)
                            && params.get_aec_ir_preview_requested();
                        if let (Some(ctrl), Some(dsp)) = (&aec_caller_ctrl, &mut aec_caller) {
                            ctrl.publish_metrics(&dsp.metrics());
                            if export_ir {
                                ctrl.try_publish_ir(dsp.export_ir_preview(64));
                            }
                        }
                        if let (Some(ctrl), Some(dsp)) = (&aec_answerer_ctrl, &mut aec_answerer) {
                            ctrl.publish_metrics(&dsp.metrics());
                            if export_ir {
                                ctrl.try_publish_ir(dsp.export_ir_preview(64));
                            }
                        }
                    }
                }
            }
        })
        .map_err(|e| format!("Failed to spawn UDP I/O thread: {}", e))?;

    let codec_tag = if use_g711 { "G.711 8kHz" } else { "PCM 48kHz" };
    let device_label = format!("UDP {} ({} -> {})", codec_tag, local_addr, peer_sock);

    Ok((
        UdpPcmSession {
            device_label,
            local_addr,
            stop,
            workers: vec![rx_thread, io_thread],
        },
        endpoints,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::SAMPLE_RATE;
    use ringbuf::traits::Producer;

    fn tone_power_at(samples: &[f32], freq_hz: f32) -> f64 {
        let mut re = 0.0f64;
        let mut im = 0.0f64;
        for (i, &s) in samples.iter().enumerate() {
            let ph = std::f64::consts::TAU * (freq_hz as f64) * (i as f64) / (SAMPLE_RATE as f64);
            re += (s as f64) * ph.cos();
            im += (s as f64) * ph.sin();
        }
        let n = samples.len().max(1) as f64;
        2.0 * (re * re + im * im).sqrt() / n
    }

    #[test]
    fn udp_pcm_bidirectional_pcm_and_g711_transfer() {
        for &use_g711 in &[false, true] {
            // Bind two ephemeral localhost UDP sockets first so neither port can race.
            let sock_a = UdpSocket::bind("127.0.0.1:0").expect("bind sock_a");
            let sock_b = UdpSocket::bind("127.0.0.1:0").expect("bind sock_b");
            let addr_a = sock_a.local_addr().unwrap();
            let addr_b = sock_b.local_addr().unwrap();

            let params_a = LiveAudioParams::new(false, 0.0, 55.0, false);
            let params_b = LiveAudioParams::new(false, 0.0, 55.0, false);

            let (_sess_a, mut eps_a) = start_udp_pcm_with_socket(
                sock_a,
                addr_b,
                DuplexMode::StereoSplit,
                false,
                use_g711,
                params_a.clone(),
                None,
            )
            .expect("start_udp_pcm A");
            let (_sess_b, mut eps_b) = start_udp_pcm_with_socket(
                sock_b,
                addr_a,
                DuplexMode::StereoSplit,
                false,
                use_g711,
                params_b.clone(),
                None,
            )
            .expect("start_udp_pcm B");

            // Push 250 ms of 1000 Hz from A (Caller TX = ch0) and 1800 Hz from B (Answerer TX = ch1).
            let n_samples = 12_000usize;
            for i in 0..n_samples {
                let s_a =
                    0.55 * (std::f32::consts::TAU * 1_000.0 * i as f32 / SAMPLE_RATE as f32).sin();
                let s_b =
                    0.55 * (std::f32::consts::TAU * 1_800.0 * i as f32 / SAMPLE_RATE as f32).sin();
                let _ = eps_a.tx_ch0.try_push(s_a);
                let _ = eps_b.tx_ch1.try_push(s_b);
            }

            // Collect RX samples over ~650 ms on both sides (accounts for 50 ms jitter cushion).
            let mut rx_on_b = Vec::with_capacity(20_000);
            let mut rx_on_a = Vec::with_capacity(20_000);
            let deadline = Instant::now() + Duration::from_millis(650);
            while Instant::now() < deadline {
                while let Some(s) = eps_b.rx_ch0.try_pop() {
                    rx_on_b.push(s);
                }
                while let Some(s) = eps_a.rx_ch1.try_pop() {
                    rx_on_a.push(s);
                }
                if rx_on_b.len() >= 14_000 && rx_on_a.len() >= 14_000 {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }

            assert!(
                rx_on_b.len() >= 8_000 && rx_on_a.len() >= 8_000,
                "UDP transfer (g711={}) did not deliver enough samples (b={}, a={})",
                use_g711,
                rx_on_b.len(),
                rx_on_a.len()
            );

            // Inspect the steady-state window where the tone is active.
            let win_b = &rx_on_b[3_000..rx_on_b.len().min(10_000)];
            let win_a = &rx_on_a[3_000..rx_on_a.len().min(10_000)];
            let amp_b_1k = tone_power_at(win_b, 1_000.0);
            let amp_b_1k8 = tone_power_at(win_b, 1_800.0);
            let amp_a_1k8 = tone_power_at(win_a, 1_800.0);
            let amp_a_1k = tone_power_at(win_a, 1_000.0);

            assert!(
                amp_b_1k > 0.30 && amp_b_1k > amp_b_1k8 * 10.0,
                "UDP A->B (g711={}) failed tone check: 1kHz={:.3}, 1.8kHz={:.3}",
                use_g711,
                amp_b_1k,
                amp_b_1k8
            );
            assert!(
                amp_a_1k8 > 0.30 && amp_a_1k8 > amp_a_1k * 10.0,
                "UDP B->A (g711={}) failed tone check: 1.8kHz={:.3}, 1kHz={:.3}",
                use_g711,
                amp_a_1k8,
                amp_a_1k
            );
            assert!(
                params_b.get_rx_rms(0) > 0.05 || amp_b_1k > 0.30,
                "Expected non-zero RX level on B"
            );
        }

        // Smoke-test the public string-address `start_udp_pcm` constructor with ephemeral port.
        let params = LiveAudioParams::new(false, 0.0, 55.0, false);
        let (sess, _eps) = start_udp_pcm(
            "127.0.0.1:0",
            "127.0.0.1:19997",
            DuplexMode::HalfDuplexMono,
            false,
            false,
            params,
            None,
        )
        .expect("start_udp_pcm string API");
        assert!(sess.device_label.contains("UDP PCM 48kHz"));
    }

    #[test]
    fn udp_pcm_v29_handshake_and_consumer_drop_produce_zero_xruns() {
        use crate::config::{HandshakeStyle, ModemPreset};
        use crate::dsp::handshake::{run_answerer_handshake, run_caller_handshake};
        use crate::telemetry::{NodeTelemetry, SharedTelemetry};

        let sock_a = UdpSocket::bind("127.0.0.1:0").expect("bind sock_a");
        let sock_b = UdpSocket::bind("127.0.0.1:0").expect("bind sock_b");
        let addr_a = sock_a.local_addr().unwrap();
        let addr_b = sock_b.local_addr().unwrap();

        let params_a = LiveAudioParams::new(false, 0.0, 55.0, false);
        let params_b = LiveAudioParams::new(false, 0.0, 55.0, false);

        let (_sess_a, eps_a) = start_udp_pcm_with_socket(
            sock_a,
            addr_b,
            DuplexMode::StereoSplit,
            false,
            false,
            params_a.clone(),
            None,
        )
        .expect("start_udp_pcm A");
        let (_sess_b, eps_b) = start_udp_pcm_with_socket(
            sock_b,
            addr_a,
            DuplexMode::StereoSplit,
            false,
            false,
            params_b.clone(),
            None,
        )
        .expect("start_udp_pcm B");

        // Drop unused opposite-role consumers just like single-node `ModemEngine::connect`.
        let AudioEndpoints {
            tx_ch0: mut tx_a,
            rx_ch1: mut rx_a,
            ..
        } = eps_a;
        let AudioEndpoints {
            tx_ch1: mut tx_b,
            rx_ch0: mut rx_b,
            ..
        } = eps_b;

        let tel_a = SharedTelemetry::new(NodeTelemetry::new("Caller", "10.66.0.1", "10.66.0.2"), None);
        let tel_b = SharedTelemetry::new(NodeTelemetry::new("Answerer", "10.66.0.2", "10.66.0.1"), None);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_b = stop.clone();

        let h_b = thread::spawn(move || {
            let res = run_answerer_handshake(
                ModemPreset::V29_9600,
                HandshakeStyle::Auto,
                0,
                &mut tx_b,
                &mut rx_b,
                0,
                false,
                &tel_b,
                &stop_b,
                Duration::from_secs(18),
            );
            // Drop `rx_b` on exit to simulate `NO CARRIER` teardown while UDP transport stays alive.
            drop(rx_b);
            drop(tx_b);
            res
        });

        let res_a = run_caller_handshake(
            ModemPreset::V29_9600,
            HandshakeStyle::Auto,
            "12",
            68,
            0,
            &mut tx_a,
            &mut rx_a,
            1,
            &tel_a,
            &stop,
            Duration::from_secs(18),
        );
        let res_b = h_b.join().expect("answerer thread panicked");
        assert!(res_a.is_ok(), "Caller V.29 UDP handshake failed: {:?}", res_a);
        assert!(res_b.is_ok(), "Answerer V.29 UDP handshake failed: {:?}", res_b);

        // Keep UDP sessions running after consumers drop (simulating `NO CARRIER` wait).
        drop(rx_a);
        drop(tx_a);
        thread::sleep(Duration::from_millis(250));

        assert_eq!(
            params_a.get_tx_underruns(),
            0,
            "Caller had unexpected TX underruns during clean V.29 UDP handshake"
        );
        assert_eq!(
            params_a.get_rx_overruns(),
            0,
            "Caller had unexpected RX overruns after consumer drop"
        );
        assert_eq!(
            params_b.get_tx_underruns(),
            0,
            "Answerer had unexpected TX underruns during clean V.29 UDP handshake"
        );
        assert_eq!(
            params_b.get_rx_overruns(),
            0,
            "Answerer had unexpected RX overruns after consumer drop"
        );
    }

    #[test]
    fn jitter_buffer_trims_only_silent_backlog_and_preserves_active_frames() {
        let mut jb = JitterBuffer::new();
        // Insert 45 active (non-silent) frames (> JITTER_TRIM_THRESHOLD = 40, < JITTER_MAX_FRAMES = 64).
        for seq in 0..45u32 {
            let mut ch0 = [0.0f32; BLOCK_48K];
            ch0.fill(0.25);
            jb.insert(
                seq,
                RxPayload::Pcm48k {
                    stereo: false,
                    channels: Box::new((ch0, ch0)),
                },
            );
        }
        // Every active frame must be delivered in exact order without being trimmed mid-burst.
        let mut popped_active = 0usize;
        while jb.pop_next().is_some() {
            popped_active += 1;
        }
        assert_eq!(popped_active, 45);

        // Now verify silent backlog exceeding JITTER_TRIM_THRESHOLD is trimmed cleanly.
        let mut jb_silent = JitterBuffer::new();
        for seq in 0..45u32 {
            let ch0 = [0.0f32; BLOCK_48K];
            jb_silent.insert(
                seq,
                RxPayload::Pcm48k {
                    stereo: false,
                    channels: Box::new((ch0, ch0)),
                },
            );
        }
        let mut popped_silent = 0usize;
        while jb_silent.pop_next().is_some() {
            popped_silent += 1;
        }
        assert!(
            popped_silent < 45,
            "Expected silent backlog above trim threshold to be trimmed, popped {}",
            popped_silent
        );
    }
}
