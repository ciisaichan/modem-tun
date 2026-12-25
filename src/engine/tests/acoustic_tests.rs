use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::bounded;
use ringbuf::traits::{Consumer, Producer};

use crate::audio::virtual_wire::start_virtual_wire;
use crate::audio::LiveAudioParams;
use crate::config::{DuplexMode, HandshakeStyle, ModemPreset, NodeRole};
use crate::dsp::framing::FLAG_TEST;
use crate::engine::lifecycle::spawn_node_lifecycle;
use crate::engine::TxPacket;
use crate::telemetry::{LinkState, NodeTelemetry, SharedTelemetry};

/// Real-time 48 kHz mono acoustic room simulator modeling two separate devices with speakers + mics:
/// each device's mic receives `100%` of its own speaker (`echo_delay_ms` OS/room latency) PLUS
/// attenuated remote speaker audio (`remote_gain`, e.g. `-18 dB`) PLUS ambient room noise.
fn spawn_acoustic_room_sim(
    echo_delay_ms: usize,
    remote_gain: f32,
    noise_sigma: f32,
    rx_agc: bool,
    stop: Arc<AtomicBool>,
) -> (JoinHandle<()>, crate::audio::AudioEndpoints) {
    use crate::audio::{allocate_ring_pairs, SoftAgc};
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};
    use std::collections::VecDeque;

    let (eps, mut tx_a_c, mut tx_b_c, mut rx_b_p, mut rx_a_p) = allocate_ring_pairs();
    let handle = thread::Builder::new()
        .name("acoustic-room-sim".to_string())
        .spawn(move || {
            let echo_delay = (echo_delay_ms * 48).max(1);
            let air_delay = 20 * 48; // 20 ms air propagation + capture latency
            let mut dl_a_echo = VecDeque::from(vec![0.0f32; echo_delay]);
            let mut dl_b_echo = VecDeque::from(vec![0.0f32; echo_delay]);
            let mut dl_a_air = VecDeque::from(vec![0.0f32; air_delay]);
            let mut dl_b_air = VecDeque::from(vec![0.0f32; air_delay]);
            let mut agc_a = SoftAgc::default();
            let mut agc_b = SoftAgc::default();
            let mut rng = StdRng::seed_from_u64(0xAC05_71C0);

            const BLOCK: usize = 240;
            let block_dur = Duration::from_micros(5_000);
            let mut next_tick = Instant::now();

            while !stop.load(Ordering::Relaxed) {
                let now = Instant::now();
                if now < next_tick {
                    thread::sleep(next_tick - now);
                }
                next_tick += block_dur;
                if next_tick + Duration::from_millis(40) < Instant::now() {
                    next_tick = Instant::now();
                }

                for _ in 0..BLOCK {
                    let sa = tx_a_c.try_pop().unwrap_or(0.0);
                    let sb = tx_b_c.try_pop().unwrap_or(0.0);

                    dl_a_echo.push_back(sa);
                    dl_b_echo.push_back(sb);
                    dl_a_air.push_back(sa);
                    dl_b_air.push_back(sb);

                    let echo_a = dl_a_echo.pop_front().unwrap_or(0.0);
                    let echo_b = dl_b_echo.pop_front().unwrap_or(0.0);
                    let air_a_to_b = dl_a_air.pop_front().unwrap_or(0.0);
                    let air_b_to_a = dl_b_air.pop_front().unwrap_or(0.0);

                    let n = if noise_sigma > 0.0 {
                        let u1 = rng.gen::<f32>().clamp(1e-7, 1.0);
                        let u2 = rng.gen::<f32>();
                        (-2.0 * u1.ln()).sqrt() * (std::f32::consts::TAU * u2).cos() * noise_sigma
                    } else {
                        0.0
                    };

                    // Device A mic hears 100% of its own speaker + attenuated Device B + noise.
                    let mic_a = (echo_a + remote_gain * air_b_to_a + n).clamp(-1.0, 1.0);
                    // Device B mic hears 100% of its own speaker + attenuated Device A + noise.
                    let mic_b = (echo_b + remote_gain * air_a_to_b - n).clamp(-1.0, 1.0);

                    let (out_a, _) = agc_a.process(mic_a, 1.0, rx_agc);
                    let (out_b, _) = agc_b.process(mic_b, 1.0, rx_agc);

                    // rx_ch1 feeds Caller (A), rx_ch0 feeds Answerer (B).
                    let _ = rx_a_p.try_push(out_a);
                    let _ = rx_b_p.try_push(out_b);
                }
            }
        })
        .unwrap();
    (handle, eps)
}

#[test]
fn acoustic_room_fdd_mono_v22bis_with_100pct_self_echo_and_weak_signal() {
    let stop = Arc::new(AtomicBool::new(false));
    // 80 ms self-echo at 0 dB, remote speaker at 0.14x (-17 dB), gentle room noise, soft AGC ON.
    let (room_h, eps) = spawn_acoustic_room_sim(80, 0.14, 0.0015, true, stop.clone());

    let params = LiveAudioParams::new(false, 0.0, 55.0, false);
    params.set_rx_agc(true);
    let ready = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let tel = SharedTelemetry::new(
        NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
        Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
    );
    tel.set_link_state(LinkState::Handshaking);

    let (tx_a_s, tx_a_r) = bounded(16);
    let (tx_b_s, tx_b_r) = bounded(16);

    let ha = spawn_node_lifecycle(
        "ac-fdd-a",
        false,
        NodeRole::Caller,
        1,
        "B->A",
        ModemPreset::V22bis,
        DuplexMode::FddMono,
        HandshakeStyle::Auto,
        false,
        eps.tx_ch0,
        eps.rx_ch1,
        eps.aec_caller,
        tx_a_r,
        None,
        None,
        ready.clone(),
        2,
        failed.clone(),
        params.clone(),
        tel.clone(),
        stop.clone(),
    );
    let hb = spawn_node_lifecycle(
        "ac-fdd-b",
        true,
        NodeRole::Answerer,
        0,
        "A->B",
        ModemPreset::V22bis,
        DuplexMode::FddMono,
        HandshakeStyle::Auto,
        false,
        eps.tx_ch1,
        eps.rx_ch0,
        eps.aec_answerer,
        tx_b_r,
        None,
        None,
        ready,
        2,
        failed,
        params,
        tel.clone(),
        stop.clone(),
    );

    let start = Instant::now();
    loop {
        let snap = tel.snapshot();
        if snap.link_state == LinkState::Online {
            break;
        }
        if snap.link_state == LinkState::NoCarrier || start.elapsed() > Duration::from_secs(12) {
            panic!("Acoustic FDD V.22bis handshake failed: {:?}", snap.logs);
        }
        thread::sleep(Duration::from_millis(50));
    }

    // Send simultaneous full-duplex frames through the shared mono acoustic room!
    tx_a_s
        .send(TxPacket {
            flags: FLAG_TEST,
            payload: b"HELLO-FROM-CALLER-A".to_vec(),
        })
        .unwrap();
    tx_b_s
        .send(TxPacket {
            flags: FLAG_TEST,
            payload: b"HELLO-FROM-ANSWERER-B".to_vec(),
        })
        .unwrap();

    let dstart = Instant::now();
    loop {
        let snap = tel.snapshot();
        let got_a_at_b = snap
            .packets
            .iter()
            .any(|p| p.direction == "A->B" && p.crc_ok && p.summary.contains("CALLER-A"));
        let got_b_at_a = snap
            .packets
            .iter()
            .any(|p| p.direction == "B->A" && p.crc_ok && p.summary.contains("ANSWERER-B"));
        if got_a_at_b && got_b_at_a {
            break;
        }
        if dstart.elapsed() > Duration::from_secs(4) {
            panic!("Acoustic FDD full-duplex data failed: {:?}", snap.packets);
        }
        thread::sleep(Duration::from_millis(40));
    }

    stop.store(true, Ordering::Relaxed);
    let _ = ha.join();
    let _ = hb.join();
    let _ = room_h.join();

    let snap = tel.snapshot();
    assert_eq!(snap.node_a.crc_errors, 0);
    assert_eq!(snap.node_b.unwrap().crc_errors, 0);
}

#[test]
fn acoustic_room_half_duplex_mono_v32_and_vx1_with_self_echo() {
    for preset in [ModemPreset::V32_9600, ModemPreset::Vx1HyperBand] {
        let stop = Arc::new(AtomicBool::new(false));
        // 80 ms 0 dB self-echo + 0.22x (-13 dB) remote speaker + ambient room noise.
        let (room_h, eps) = spawn_acoustic_room_sim(80, 0.22, 0.001, true, stop.clone());

        let params = LiveAudioParams::new(false, 0.0, 55.0, false);
        params.set_rx_agc(true);
        params.set_echo_blank_ms(220);

        let ready = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let tel = SharedTelemetry::new(
            NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
            Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
        );
        tel.set_link_state(LinkState::Handshaking);

        let (tx_a_s, tx_a_r) = bounded(16);
        let (tx_b_s, tx_b_r) = bounded(16);

        let ha = spawn_node_lifecycle(
            "ac-hd-a",
            false,
            NodeRole::Caller,
            1,
            "B->A",
            preset,
            DuplexMode::HalfDuplexMono,
            HandshakeStyle::Auto,
            false,
            eps.tx_ch0,
            eps.rx_ch1,
            eps.aec_caller,
            tx_a_r,
            None,
            None,
            ready.clone(),
            2,
            failed.clone(),
            params.clone(),
            tel.clone(),
            stop.clone(),
        );
        let hb = spawn_node_lifecycle(
            "ac-hd-b",
            true,
            NodeRole::Answerer,
            0,
            "A->B",
            preset,
            DuplexMode::HalfDuplexMono,
            HandshakeStyle::Auto,
            false,
            eps.tx_ch1,
            eps.rx_ch0,
            eps.aec_answerer,
            tx_b_r,
            None,
            None,
            ready,
            2,
            failed,
            params,
            tel.clone(),
            stop.clone(),
        );

        let start = Instant::now();
        loop {
            let snap = tel.snapshot();
            if snap.link_state == LinkState::Online {
                break;
            }
            if snap.link_state == LinkState::NoCarrier
                || start.elapsed() > Duration::from_secs(14)
            {
                panic!(
                    "Acoustic Half-Duplex {:?} handshake failed: {:?}",
                    preset, snap.logs
                );
            }
            thread::sleep(Duration::from_millis(50));
        }

        // First A -> B, verify B receives it and A NEVER demodulates its own echo!
        tx_a_s
            .send(TxPacket {
                flags: FLAG_TEST,
                payload: b"UNIQUE-FROM-A".to_vec(),
            })
            .unwrap();

        let d1 = Instant::now();
        loop {
            let snap = tel.snapshot();
            let b_got_a = snap
                .packets
                .iter()
                .any(|p| p.direction == "A->B" && p.crc_ok && p.summary.contains("UNIQUE-FROM-A"));
            if b_got_a {
                break;
            }
            if d1.elapsed() > Duration::from_secs(4) {
                panic!("Half-Duplex {:?} A->B failed: {:?}", preset, snap.packets);
            }
            thread::sleep(Duration::from_millis(40));
        }

        // Wait for A's echo blanking tail to clear, then B -> A!
        thread::sleep(Duration::from_millis(260));
        tx_b_s
            .send(TxPacket {
                flags: FLAG_TEST,
                payload: b"UNIQUE-FROM-B".to_vec(),
            })
            .unwrap();

        let d2 = Instant::now();
        loop {
            let snap = tel.snapshot();
            let a_got_b = snap
                .packets
                .iter()
                .any(|p| p.direction == "B->A" && p.crc_ok && p.summary.contains("UNIQUE-FROM-B"));
            if a_got_b {
                break;
            }
            if d2.elapsed() > Duration::from_secs(4) {
                panic!("Half-Duplex {:?} B->A failed: {:?}", preset, snap.packets);
            }
            thread::sleep(Duration::from_millis(40));
        }

        stop.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();
        let _ = room_h.join();

        let snap = tel.snapshot();
        // Verify ZERO self-echo reception on either side!
        assert!(
            !snap
                .packets
                .iter()
                .any(|p| p.direction == "B->A" && p.summary.contains("UNIQUE-FROM-A")),
            "Caller {:?} demodulated its OWN acoustic echo! {:?}",
            preset,
            snap.packets
        );
        assert!(
            !snap
                .packets
                .iter()
                .any(|p| p.direction == "A->B" && p.summary.contains("UNIQUE-FROM-B")),
            "Answerer {:?} demodulated its OWN acoustic echo! {:?}",
            preset,
            snap.packets
        );
    }
}

#[test]
fn duplex_mode_normalizes_cleanly_between_fdd_and_half_duplex() {
    for preset in [
        ModemPreset::Bell103,
        ModemPreset::V21,
        ModemPreset::V22,
        ModemPreset::V22bis,
    ] {
        assert_eq!(
            DuplexMode::HalfDuplexMono.normalize_for_preset(preset),
            DuplexMode::FddMono
        );
        assert!(DuplexMode::FddMono.is_supported_for(preset));
        assert!(!DuplexMode::HalfDuplexMono.is_supported_for(preset));
        assert!(DuplexMode::StereoSplit.is_supported_for(preset));
    }

    for preset in [
        ModemPreset::Bell202,
        ModemPreset::V32_4800,
        ModemPreset::V29_9600,
        ModemPreset::V32_9600,
        ModemPreset::Vx1HyperBand,
        ModemPreset::Vx2HyperOfdm,
    ] {
        assert_eq!(
            DuplexMode::FddMono.normalize_for_preset(preset),
            DuplexMode::HalfDuplexMono
        );
        assert!(DuplexMode::HalfDuplexMono.is_supported_for(preset));
        assert!(!DuplexMode::FddMono.is_supported_for(preset));
        assert!(DuplexMode::StereoSplit.is_supported_for(preset));
    }
}

#[test]
fn mono_loopback_handshakes_and_immediate_ping_replies_succeed() {
    // Test every mono preset in its normalized mono mode:
    // - FDD-capable presets (Bell 103, V.21, V.22bis) -> true full-duplex FddMono
    // - Single-band presets (Bell 202, V.29, V.X1)    -> echo-blanked HalfDuplexMono
    // Importantly, Node B sends its reply with ZERO sleep (< 1 ms, just like the OS kernel
    // ICMP Echo Reply on utun!), directly testing that Half-Duplex turnaround & post-TX yield
    // prevent the reply from being swallowed by Node A's post-TX echo-blanking window.
    let cases: &[(ModemPreset, DuplexMode, usize, usize)] = &[
        (ModemPreset::V29_9600, DuplexMode::HalfDuplexMono, 3, 84),
        (ModemPreset::Bell202, DuplexMode::HalfDuplexMono, 2, 64),
        (ModemPreset::Vx1HyperBand, DuplexMode::HalfDuplexMono, 3, 84),
        (ModemPreset::Vx2HyperOfdm, DuplexMode::HalfDuplexMono, 3, 84),
        (ModemPreset::Bell103, DuplexMode::FddMono, 1, 20),
        (ModemPreset::V21, DuplexMode::FddMono, 1, 20),
        (ModemPreset::V22bis, DuplexMode::FddMono, 2, 64),
    ];

    for &(preset, duplex, rounds, pkt_len) in cases {
        assert_eq!(duplex.normalize_for_preset(preset), duplex);
        let params = LiveAudioParams::new(false, 0.0, 55.0, false);
        params.set_echo_blank_ms(260);
        let (vw, eps) = start_virtual_wire(duplex, params.clone(), false);

        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let tel = SharedTelemetry::new(
            NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
            Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
        );
        tel.set_link_state(LinkState::Handshaking);

        let (tx_a_s, tx_a_r) = bounded(16);
        let (tx_b_s, tx_b_r) = bounded(16);

        let ha = spawn_node_lifecycle(
            "mono-lb-a",
            false,
            NodeRole::Caller,
            1,
            "B->A",
            preset,
            duplex,
            HandshakeStyle::Auto,
            true,
            eps.tx_ch0,
            eps.rx_ch1,
            eps.aec_caller,
            tx_a_r,
            None,
            None,
            ready.clone(),
            2,
            failed.clone(),
            params.clone(),
            tel.clone(),
            stop.clone(),
        );
        let hb = spawn_node_lifecycle(
            "mono-lb-b",
            true,
            NodeRole::Answerer,
            0,
            "A->B",
            preset,
            duplex,
            HandshakeStyle::Auto,
            true,
            eps.tx_ch1,
            eps.rx_ch0,
            eps.aec_answerer,
            tx_b_r,
            None,
            None,
            ready,
            2,
            failed,
            params,
            tel.clone(),
            stop.clone(),
        );

        let start = Instant::now();
        loop {
            let snap = tel.snapshot();
            if snap.link_state == LinkState::Online {
                break;
            }
            if snap.link_state == LinkState::NoCarrier
                || start.elapsed() > Duration::from_secs(14)
            {
                panic!(
                    "Mono {:?} ({:?}) handshake failed: {:?}",
                    preset, duplex, snap.logs
                );
            }
            thread::sleep(Duration::from_millis(40));
        }

        // Simulate live kernel ping-pong: Node A sends ICMP-sized REQ, and the instant
        // Node B decodes it (< 5 ms poll, ZERO turnaround sleep), Node B queues RPL!
        for seq in 0..rounds {
            let req_tag = format!("PING-REQ-{}", seq);
            let mut req_payload = req_tag.as_bytes().to_vec();
            req_payload.resize(pkt_len.max(req_payload.len()), b'A');
            tx_a_s
                .send(TxPacket {
                    flags: FLAG_TEST,
                    payload: req_payload,
                })
                .unwrap();

            // Wait for Node B to receive REQ, then IMMEDIATELY send RPL (zero sleep!).
            let d_req = Instant::now();
            loop {
                let snap = tel.snapshot();
                if snap
                    .packets
                    .iter()
                    .any(|p| p.direction == "A->B" && p.crc_ok && p.summary.contains(&req_tag))
                {
                    break;
                }
                if d_req.elapsed() > Duration::from_secs(6) {
                    panic!(
                        "Mono {:?} ({:?}) seq {} A->B timed out: {:?}",
                        preset, duplex, seq, snap.packets
                    );
                }
                thread::sleep(Duration::from_millis(5));
            }

            let rpl_tag = format!("PING-RPL-{}", seq);
            let mut rpl_payload = rpl_tag.as_bytes().to_vec();
            rpl_payload.resize(pkt_len.max(rpl_payload.len()), b'B');
            tx_b_s
                .send(TxPacket {
                    flags: FLAG_TEST,
                    payload: rpl_payload,
                })
                .unwrap();

            // On V.29 Half-Duplex seq 0, ALSO enqueue a back-to-back A->B packet right away
            // to prove Node A's post-TX yield lets Node B's reply through instead of starving it!
            let queued_extra = preset == ModemPreset::V29_9600 && seq == 0;
            if queued_extra {
                tx_a_s
                    .send(TxPacket {
                        flags: FLAG_TEST,
                        payload: b"BACKLOG-PING-A".to_vec(),
                    })
                    .unwrap();
            }

            let d_rpl = Instant::now();
            loop {
                let snap = tel.snapshot();
                let got_rpl = snap
                    .packets
                    .iter()
                    .any(|p| p.direction == "B->A" && p.crc_ok && p.summary.contains(&rpl_tag));
                let got_extra = !queued_extra
                    || snap.packets.iter().any(|p| {
                        p.direction == "A->B"
                            && p.crc_ok
                            && p.summary.contains("BACKLOG-PING-A")
                    });
                if got_rpl && got_extra {
                    break;
                }
                if d_rpl.elapsed() > Duration::from_secs(6) {
                    panic!(
                        "Mono {:?} ({:?}) seq {} B->A reply timed out: {:?}",
                        preset, duplex, seq, snap.packets
                    );
                }
                thread::sleep(Duration::from_millis(10));
            }
        }

        let snap = tel.snapshot();
        assert_eq!(
            snap.node_a.crc_errors, 0,
            "Mono {:?} ({:?}) had Caller CRC errors: {:?}",
            preset, duplex, snap.packets
        );
        assert_eq!(
            snap.node_b.as_ref().unwrap().crc_errors,
            0,
            "Mono {:?} ({:?}) had Answerer CRC errors: {:?}",
            preset, duplex, snap.packets
        );

        stop.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();
        drop(vw);
    }
}
