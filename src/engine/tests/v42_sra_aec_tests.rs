use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::bounded;

use crate::audio::virtual_wire::start_virtual_wire;
use crate::audio::LiveAudioParams;
use crate::config::{DuplexMode, HandshakeStyle, ModemPreset, NodeRole, Vx2Profile};
use crate::dsp::framing::FLAG_TEST;
use crate::engine::lifecycle::spawn_node_lifecycle_with_options;
use crate::engine::{LinkOptions, TxPacket};
use crate::telemetry::{LinkState, NodeTelemetry, SharedTelemetry};

#[test]
fn v42_lapm_arq_recovers_forced_noise_corruption_and_compresses_text() {
    // End-to-end live test: inject a severe 0 dB noise burst during transmission on V.X1
    // so at least one physical frame gets corrupted (CRC-ERR), then restore SNR and verify
    // V.42 LAPM automatically retransmits & delivers 100% of all 6 compressible frames!
    let params = LiveAudioParams::new(false, 0.0, 55.0, false);
    let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params.clone(), false);

    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let tel = SharedTelemetry::new(
        NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
        Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
    );
    tel.set_link_state(LinkState::Online);
    tel.set_v42_mode(true, true);

    let (tx_a_s, tx_a_r) = bounded(16);
    let (_tx_b_s, tx_b_r) = bounded(16);

    let opts = LinkOptions {
        v42_enabled: true,
        v42bis_enabled: true,
        ..LinkOptions::default()
    };

    let ha = spawn_node_lifecycle_with_options(
        "v42-a",
        false,
        NodeRole::Caller,
        1,
        "B->A",
        ModemPreset::Vx1HyperBand,
        DuplexMode::StereoSplit,
        HandshakeStyle::Off,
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
        opts.clone(),
    );
    let hb = spawn_node_lifecycle_with_options(
        "v42-b",
        true,
        NodeRole::Answerer,
        0,
        "A->B",
        ModemPreset::Vx1HyperBand,
        DuplexMode::StereoSplit,
        HandshakeStyle::Off,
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
        params.clone(),
        tel.clone(),
        stop.clone(),
        opts,
    );

    thread::sleep(Duration::from_millis(80));

    // Send 6 highly compressible 512B text frames; jam the line for 120 ms mid-burst!
    for k in 0..6usize {
        let mut text = format!("V.42-FRAME #{:02} ", k).into_bytes();
        while text.len() < 512 {
            text.extend_from_slice(b"MODEM-TUN V.42 LAPM + V.42bis COMPRESSION TEST ");
        }
        text.truncate(512);
        tx_a_s
            .send(TxPacket {
                flags: FLAG_TEST,
                payload: text,
            })
            .unwrap();
        if k == 1 {
            // Jam channel briefly to force a real physical CRC-ERR / lost frame!
            params.set_snr_db(0.0);
            thread::sleep(Duration::from_millis(120));
            params.set_snr_db(55.0);
        } else {
            thread::sleep(Duration::from_millis(35));
        }
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snap = tel.snapshot();
        let delivered = snap
            .packets
            .iter()
            .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 512)
            .count();
        if delivered >= 6 {
            break;
        }
        if Instant::now() > deadline {
            stop.store(true, Ordering::Relaxed);
            let _ = ha.join();
            let _ = hb.join();
            panic!(
                "V.42 ARQ did not recover all 6 frames (got {}/6): retx={} crc_err={} pkts={:?}",
                delivered,
                snap.node_a.v42_retransmits,
                snap.node_b.as_ref().unwrap().crc_errors,
                snap.packets
            );
        }
        thread::sleep(Duration::from_millis(25));
    }

    let snap = tel.snapshot();
    let delivered = snap
        .packets
        .iter()
        .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 512)
        .count();
    let ratio = snap.node_a.compression_ratio();
    let retx = snap.node_a.v42_retransmits;
    println!(
        "V.42 ARQ + V.42bis E2E: delivered={}/6 retx={} crc_err={} comp_ratio={:.2}x",
        delivered,
        retx,
        snap.node_b.as_ref().unwrap().crc_errors,
        ratio
    );
    assert_eq!(delivered, 6, "all 6 frames must be delivered cleanly");
    assert!(retx >= 1, "expected at least 1 V.42 ARQ retransmission after 0 dB jam");
    assert!(
        ratio >= 2.0,
        "expected >=2.0x V.42bis compression ratio on text, got {:.2}x",
        ratio
    );

    stop.store(true, Ordering::Relaxed);
    let _ = ha.join();
    let _ = hb.join();
    drop(vw);
}

#[test]
fn vx2_dynamic_sra_steps_down_on_noise_and_recovers_to_1024qam() {
    // End-to-end V.X2 SRA test: start clean at 169.3k 1024-QAM -> drop SNR to 19 dB mid-call
    // -> verify automatic hitless step-down (with zero lost packets under V.42) -> restore SNR
    // to 48 dB -> verify automatic hitless step-up back to 1024-QAM!
    let params = LiveAudioParams::new(false, 0.0, 55.0, false);
    let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params.clone(), false);

    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let tel = SharedTelemetry::new(
        NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
        Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
    );
    tel.set_link_state(LinkState::Online);
    tel.set_negotiated_vx2_profile(Some(Vx2Profile::turbo_48k_1024qam()));
    tel.set_v42_mode(true, true);

    let (tx_a_s, tx_a_r) = bounded(32);
    let (_tx_b_s, tx_b_r) = bounded(32);

    let opts = LinkOptions {
        v42_enabled: true,
        v42bis_enabled: false, // keep uncompressed random payloads at steady wire size
        sra_enabled: true,
        ..LinkOptions::default()
    };

    let ha = spawn_node_lifecycle_with_options(
        "sra-a",
        false,
        NodeRole::Caller,
        1,
        "B->A",
        ModemPreset::Vx2HyperOfdm,
        DuplexMode::StereoSplit,
        HandshakeStyle::Off,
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
        opts.clone(),
    );
    let hb = spawn_node_lifecycle_with_options(
        "sra-b",
        true,
        NodeRole::Answerer,
        0,
        "A->B",
        ModemPreset::Vx2HyperOfdm,
        DuplexMode::StereoSplit,
        HandshakeStyle::Off,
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
        params.clone(),
        tel.clone(),
        stop.clone(),
        opts,
    );

    thread::sleep(Duration::from_millis(80));
    let make_pkt = |k: usize| -> Vec<u8> {
        (0..320)
            .map(|i| ((i * 73 + k * 41 + 17) & 0xFF) as u8)
            .collect()
    };

    // Stage 1: Clean 1024-QAM baseline (2 frames).
    for k in 0..2 {
        tx_a_s
            .send(TxPacket {
                flags: FLAG_TEST,
                payload: make_pkt(k),
            })
            .unwrap();
        thread::sleep(Duration::from_millis(120));
    }
    let s1 = tel.snapshot();
    let bps_start = s1
        .node_a
        .tx_vx2_profile
        .unwrap_or_else(Vx2Profile::turbo_48k_1024qam)
        .net_bitrate_bps();
    assert!(bps_start >= 160_000, "should start at 1024-QAM, got {}", bps_start);

    // Stage 2: Drop line SNR to 19 dB mid-call! Pump frames so B measures the drop and sends SRA step-down!
    params.set_snr_db(19.0);
    let mut stepped_down_bps = bps_start;
    let down_deadline = Instant::now() + Duration::from_secs(6);
    let mut seq = 2usize;
    while Instant::now() < down_deadline {
        tx_a_s
            .send(TxPacket {
                flags: FLAG_TEST,
                payload: make_pkt(seq),
            })
            .unwrap();
        seq += 1;
        thread::sleep(Duration::from_millis(180));
        let snap = tel.snapshot();
        if let Some(p) = snap.node_a.tx_vx2_profile {
            if p.net_bitrate_bps() < 120_000 {
                stepped_down_bps = p.net_bitrate_bps();
                break;
            }
        }
    }
    assert!(
        stepped_down_bps < 120_000,
        "V.X2 SRA failed to step down under 19 dB SNR (stayed at {} bps, logs={:?})",
        stepped_down_bps,
        tel.snapshot().logs
    );

    // Stage 3: Restore clean SNR (55 dB) and verify SRA automatically steps UP back >= 150k!
    params.set_snr_db(55.0);
    let mut recovered_bps = stepped_down_bps;
    let up_deadline = Instant::now() + Duration::from_secs(7);
    while Instant::now() < up_deadline {
        tx_a_s
            .send(TxPacket {
                flags: FLAG_TEST,
                payload: make_pkt(seq),
            })
            .unwrap();
        seq += 1;
        thread::sleep(Duration::from_millis(220));
        let snap = tel.snapshot();
        if let Some(p) = snap.node_a.tx_vx2_profile {
            if p.net_bitrate_bps() >= 150_000 {
                recovered_bps = p.net_bitrate_bps();
                break;
            }
        }
    }
    let final_snap = tel.snapshot();
    println!(
        "V.X2 Dynamic SRA: start={}k -> noisy(19dB)={}k -> recovered={}k (switches={})",
        bps_start / 1000,
        stepped_down_bps / 1000,
        recovered_bps / 1000,
        final_snap.node_a.sra_switches
    );
    assert!(
        recovered_bps >= 150_000,
        "V.X2 SRA failed to climb back up after SNR recovered (got {} bps, logs={:?})",
        recovered_bps,
        final_snap.logs
    );
    assert!(final_snap.node_a.sra_switches >= 2);

    stop.store(true, Ordering::Relaxed);
    let _ = ha.join();
    let _ = hb.join();
    drop(vw);
}

#[test]
#[ignore = "AEC 2-wire full-duplex mode is experimental; run explicitly with `cargo test --release -- --ignored`"]
fn aec_full_duplex_mono_simultaneous_bidirectional_v32_vx1_vx2() {
    // Full-stack Virtual Wire test with realistic 22 ms reverberant room echo simulator ON:
    // proves true 2-wire simultaneous bidirectional full-duplex on ONE shared mono channel!
    let cases: &[(&str, ModemPreset, HandshakeStyle)] = &[
        ("V.32 9600", ModemPreset::V32_9600, HandshakeStyle::Off),
        ("V.X1 80k", ModemPreset::Vx1HyperBand, HandshakeStyle::Off),
        ("V.X2 HyperOFDM (Live HS+EC-TRN)", ModemPreset::Vx2HyperOfdm, HandshakeStyle::Auto),
    ];

    for &(label, preset, hs_style) in cases {
        let params = LiveAudioParams::new(false, 0.0, 42.0, false);
        params.set_room_echo_enabled(true);
        params.set_room_echo_delay_ms(22);

        let (vw, eps) =
            start_virtual_wire(DuplexMode::AecFullDuplexMono, params.clone(), false);

        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let tel = SharedTelemetry::new(
            NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
            Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
        );
        tel.set_link_state(LinkState::Handshaking);
        tel.set_v42_mode(true, true);

        let (tx_a_s, tx_a_r) = bounded(32);
        let (tx_b_s, tx_b_r) = bounded(32);

        let opts = LinkOptions {
            v42_enabled: true,
            v42bis_enabled: false,
            sra_enabled: preset == ModemPreset::Vx2HyperOfdm,
            ..LinkOptions::default()
        };

        let ha = spawn_node_lifecycle_with_options(
            "aec-a",
            false,
            NodeRole::Caller,
            1,
            "B->A",
            preset,
            DuplexMode::AecFullDuplexMono,
            hs_style,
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
            opts.clone(),
        );
        let hb = spawn_node_lifecycle_with_options(
            "aec-b",
            true,
            NodeRole::Answerer,
            0,
            "A->B",
            preset,
            DuplexMode::AecFullDuplexMono,
            hs_style,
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
            params.clone(),
            tel.clone(),
            stop.clone(),
            opts,
        );

        // Wait for Handshake + Alternating EC-TRN -> ONLINE!
        let online_deadline = Instant::now() + Duration::from_secs(12);
        while tel.snapshot().link_state != LinkState::Online {
            if Instant::now() > online_deadline {
                stop.store(true, Ordering::Relaxed);
                let _ = ha.join();
                let _ = hb.join();
                panic!(
                    "[{}] AEC 2-wire failed to reach ONLINE: state={:?} logs={:?}",
                    label,
                    tel.snapshot().link_state,
                    tel.snapshot().logs
                );
            }
            thread::sleep(Duration::from_millis(25));
        }

        // Blast 3 frames in BOTH directions SIMULTANEOUSLY on the single mono channel!
        for k in 0..3usize {
            let pa: Vec<u8> = (0..220).map(|i| ((i * 29 + k * 17 + 5) & 0xFF) as u8).collect();
            let pb: Vec<u8> = (0..220).map(|i| ((i * 43 + k * 31 + 9) & 0xFF) as u8).collect();
            tx_a_s
                .send(TxPacket {
                    flags: FLAG_TEST,
                    payload: pa,
                })
                .unwrap();
            tx_b_s
                .send(TxPacket {
                    flags: FLAG_TEST,
                    payload: pb,
                })
                .unwrap();
            thread::sleep(Duration::from_millis(35));
        }

        let data_deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let snap = tel.snapshot();
            let ab_ok = snap
                .packets
                .iter()
                .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 220)
                .count();
            let ba_ok = snap
                .packets
                .iter()
                .filter(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 220)
                .count();
            if ab_ok >= 3 && ba_ok >= 3 {
                break;
            }
            if Instant::now() > data_deadline {
                stop.store(true, Ordering::Relaxed);
                let _ = ha.join();
                let _ = hb.join();
                panic!(
                    "[{}] Simultaneous 2-wire AEC FDX incomplete (A->B={}/3, B->A={}/3) ERLE=({:.1},{:.1})dB CRC=({},{}) HDR=({},{}) RETX=({},{}) pkts={:?} logs={:?}",
                    label,
                    ab_ok,
                    ba_ok,
                    snap.node_a.aec_erle_db,
                    snap.node_b.as_ref().unwrap().aec_erle_db,
                    snap.node_b.as_ref().unwrap().crc_errors,
                    snap.node_a.crc_errors,
                    snap.node_b.as_ref().unwrap().header_errors,
                    snap.node_a.header_errors,
                    snap.node_a.v42_retransmits,
                    snap.node_b.as_ref().unwrap().v42_retransmits,
                    snap.packets,
                    snap.logs
                );
            }
            thread::sleep(Duration::from_millis(25));
        }

        let snap = tel.snapshot();
        let erle_a = snap.node_a.aec_erle_db;
        let erle_b = snap.node_b.as_ref().unwrap().aec_erle_db;
        let delay_a = snap.node_a.aec_delay_ms;
        let delay_b = snap.node_b.as_ref().unwrap().aec_delay_ms;
        println!(
            "AEC 2-Wire FDX E2E [{}] (22ms Room Echo): A(ERLE={:.1}dB D={:.1}ms) B(ERLE={:.1}dB D={:.1}ms) | A->B=3/3 B->A=3/3 CRC_ERR=({},{})",
            label,
            erle_a,
            delay_a,
            erle_b,
            delay_b,
            snap.node_b.as_ref().unwrap().crc_errors,
            snap.node_a.crc_errors
        );
        assert!(
            erle_a >= 28.0 && erle_b >= 28.0,
            "[{}] Expected >= 28 dB live ERLE on both nodes, got ({:.1}, {:.1}) dB",
            label,
            erle_a,
            erle_b
        );
        assert!(
            (delay_a - 21.0).abs() <= 2.5 && (delay_b - 21.0).abs() <= 2.5,
            "[{}] Expected ~21 ms bulk delay (22ms - 1ms precursor), got ({:.1}, {:.1}) ms",
            label,
            delay_a,
            delay_b
        );

        stop.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();
        drop(vw);
    }
}

#[test]
fn v29_9600_bulk_image_stream_matches_wire_speed_with_zero_spurious_v42_retx() {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    let run_burst = |v42_on: bool| -> (f64, u64, u64) {
        let params = LiveAudioParams::new(false, 0.0, 55.0, false);
        let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params.clone(), false);

        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let tel = SharedTelemetry::new(
            NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
            Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
        );
        tel.set_link_state(LinkState::Online);
        tel.set_v42_mode(v42_on, v42_on);

        let (tx_a_s, tx_a_r) = bounded(32);
        let (_tx_b_s, tx_b_r) = bounded(32);

        let opts = LinkOptions {
            v42_enabled: v42_on,
            v42bis_enabled: v42_on,
            ..LinkOptions::default()
        };

        let ha = spawn_node_lifecycle_with_options(
            "v29-perf-a",
            false,
            NodeRole::Caller,
            1,
            "B->A",
            ModemPreset::V29_9600,
            DuplexMode::StereoSplit,
            HandshakeStyle::Off,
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
            opts.clone(),
        );
        let hb = spawn_node_lifecycle_with_options(
            "v29-perf-b",
            true,
            NodeRole::Answerer,
            0,
            "A->B",
            ModemPreset::V29_9600,
            DuplexMode::StereoSplit,
            HandshakeStyle::Off,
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
            params.clone(),
            tel.clone(),
            stop.clone(),
            opts,
        );

        thread::sleep(Duration::from_millis(60));

        // 12 x 576B incompressible image-like packets (~6.9 KB), streamed back-to-back like HTTP/TCP.
        const N_PKTS: usize = 12;
        let mut rng = StdRng::seed_from_u64(0x29_1657);
        let start = Instant::now();
        for _ in 0..N_PKTS {
            let mut payload = vec![0u8; 576];
            rng.fill(&mut payload[..]);
            tx_a_s
                .send(TxPacket {
                    flags: FLAG_TEST,
                    payload,
                })
                .unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let snap = tel.snapshot();
            let delivered = snap
                .packets
                .iter()
                .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 576)
                .count();
            if delivered >= N_PKTS {
                break;
            }
            if Instant::now() > deadline {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        let elapsed = start.elapsed().as_secs_f64();
        let snap = tel.snapshot();
        let retx = snap.node_a.v42_retransmits;
        let crc_err = snap.node_b.as_ref().unwrap().crc_errors;

        stop.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();
        drop(vw);
        (elapsed, retx, crc_err)
    };

    let (raw_secs, _, raw_crc) = run_burst(false);
    let (v42_secs, v42_retx, v42_crc) = run_burst(true);
    println!(
        "V.29 9600 12x576B bulk stream: raw={:.2}s (crc_err={}) | V.42={:.2}s (retx={}, crc_err={}) | ratio={:.2}x",
        raw_secs,
        raw_crc,
        v42_secs,
        v42_retx,
        v42_crc,
        v42_secs / raw_secs.max(0.1)
    );
    assert_eq!(raw_crc, 0);
    assert_eq!(v42_crc, 0);
    assert_eq!(
        v42_retx, 0,
        "V.42 must incur ZERO spurious T401 retransmissions on a clean V.29 9600 bulk stream!"
    );
    assert!(
        v42_secs <= raw_secs * 1.08 + 0.25,
        "V.29 V.42 bulk throughput regressed too far vs raw wire speed: v42={:.2}s vs raw={:.2}s",
        v42_secs,
        raw_secs
    );
}
