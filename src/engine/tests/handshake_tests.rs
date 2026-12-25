use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::bounded;

use crate::audio::virtual_wire::start_virtual_wire;
use crate::audio::LiveAudioParams;
use crate::config::{DuplexMode, HandshakeStyle, ModemPreset, NodeRole, Vx1Tier};
use crate::dsp::framing::{FLAG_IPV4, FLAG_TEST};
use crate::engine::lifecycle::spawn_node_lifecycle;
use crate::engine::TxPacket;
use crate::telemetry::{LinkState, NodeTelemetry, SharedTelemetry};

#[test]
fn live_v8_v34_handshake_then_v29_data_over_virtual_wire() {
    let params = LiveAudioParams::new(false, 0.0, 28.0, true);
    let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params.clone(), false);

    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let tel = SharedTelemetry::new(
        NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
        Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
    );
    tel.set_link_state(LinkState::Handshaking);

    let (tx_a_s, tx_a_r) = bounded(32);
    let (tx_b_s, tx_b_r) = bounded(32);

    let ha = spawn_node_lifecycle(
        "hs-a",
        false,
        NodeRole::Caller,
        1,
        "B->A",
        ModemPreset::V29_9600,
        DuplexMode::StereoSplit,
        HandshakeStyle::ClassicV8V34,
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
        "hs-b",
        true,
        NodeRole::Answerer,
        0,
        "A->B",
        ModemPreset::V29_9600,
        DuplexMode::StereoSplit,
        HandshakeStyle::ClassicV8V34,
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

    // Wait up to 12 seconds for real-time 6.5s V.8+V.34 handshake to complete.
    let start = Instant::now();
    loop {
        let snap = tel.snapshot();
        if snap.link_state == LinkState::Online {
            break;
        }
        if snap.link_state == LinkState::NoCarrier {
            panic!("Handshake unexpectedly failed with NO CARRIER: {:?}", snap.logs);
        }
        if start.elapsed() > Duration::from_secs(12) {
            panic!("Handshake timed out: stage={} logs={:?}", snap.handshake_stage, snap.logs);
        }
        thread::sleep(Duration::from_millis(50));
    }

    // Verify both nodes measured real acoustic SNR during V.34 L1/L2 comb probing!
    let snap_hs = tel.snapshot();
    assert!(snap_hs.node_a.measured_snr_db.is_some());
    assert!(snap_hs.node_b.as_ref().unwrap().measured_snr_db.is_some());

    // Now send real IP packets over the negotiated V.29 9600 bps link.
    let base_a = snap_hs.node_a.rx_packets;
    let base_b = snap_hs.node_b.as_ref().unwrap().rx_packets;
    for i in 0..3u8 {
        let mut p = vec![0x45u8; 44];
        p[19] = i;
        tx_a_s.send(TxPacket { flags: FLAG_IPV4, payload: p.clone() }).unwrap();
        tx_b_s.send(TxPacket { flags: FLAG_IPV4, payload: p }).unwrap();
    }

    let data_start = Instant::now();
    loop {
        let snap = tel.snapshot();
        if snap.node_a.rx_packets >= base_a + 3
            && snap.node_b.as_ref().unwrap().rx_packets >= base_b + 3
        {
            break;
        }
        if data_start.elapsed() > Duration::from_secs(4) {
            panic!("Post-handshake IP packets timed out");
        }
        thread::sleep(Duration::from_millis(25));
    }

    stop.store(true, Ordering::Relaxed);
    let _ = ha.join();
    let _ = hb.join();
    drop(vw);

    let final_snap = tel.snapshot();
    assert_eq!(final_snap.node_a.crc_errors, 0);
    assert_eq!(final_snap.node_b.unwrap().crc_errors, 0);
}

#[test]
fn era_specific_v22bis_and_v32_handshakes_succeed() {
    for (preset, duplex) in [
        (ModemPreset::V22bis, DuplexMode::FddMono),
        (ModemPreset::V32_9600, DuplexMode::StereoSplit),
    ] {
        let params = LiveAudioParams::new(false, 0.0, 35.0, true);
        let (vw, eps) = start_virtual_wire(duplex, params.clone(), false);

        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let tel = SharedTelemetry::new(
            NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
            Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
        );
        tel.set_link_state(LinkState::Handshaking);

        let (_tx_a_s, tx_a_r) = bounded(8);
        let (_tx_b_s, tx_b_r) = bounded(8);

        let ha = spawn_node_lifecycle(
            "era-a",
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
            "era-b",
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
            if snap.link_state == LinkState::NoCarrier {
                panic!("{:?} handshake failed: {:?}", preset, snap.logs);
            }
            if start.elapsed() > Duration::from_secs(10) {
                panic!("{:?} handshake timed out: {:?}", preset, snap.logs);
            }
            thread::sleep(Duration::from_millis(50));
        }

        stop.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();
        drop(vw);
    }
}

#[test]
fn handshake_reports_no_carrier_on_0db_noise_line() {
    let params = LiveAudioParams::new(false, 0.0, 0.0, false);
    let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params.clone(), false);

    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let tel = SharedTelemetry::new(
        NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
        Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
    );
    tel.set_link_state(LinkState::Handshaking);

    let (_tx_a_s, tx_a_r) = bounded(8);
    let (_tx_b_s, tx_b_r) = bounded(8);

    let ha = spawn_node_lifecycle(
        "nc-a",
        false,
        NodeRole::Caller,
        1,
        "B->A",
        ModemPreset::V29_9600,
        DuplexMode::StereoSplit,
        HandshakeStyle::ClassicV8V34,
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
        "nc-b",
        true,
        NodeRole::Answerer,
        0,
        "A->B",
        ModemPreset::V29_9600,
        DuplexMode::StereoSplit,
        HandshakeStyle::ClassicV8V34,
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
        if snap.link_state == LinkState::NoCarrier {
            break;
        }
        if snap.link_state == LinkState::Online {
            panic!("Handshake should NOT succeed at 0 dB SNR");
        }
        if start.elapsed() > Duration::from_secs(10) {
            panic!("Expected NO CARRIER within 10s");
        }
        thread::sleep(Duration::from_millis(50));
    }

    stop.store(true, Ordering::Relaxed);
    let _ = ha.join();
    let _ = hb.join();
    drop(vw);
}

#[test]
fn live_vx1_handshake_negotiates_80k_clean_and_falls_back_on_pstn() {
    let scenarios: &[(&str, f32, bool, Vx1Tier)] = &[
        ("clean-wideband", 55.0, false, Vx1Tier::T4Turbo80k),
        ("noisy-16dB", 16.5, false, Vx1Tier::T1Robust16k),
        ("pstn-filtered", 55.0, true, Vx1Tier::VbPstn4800),
    ];

    for &(name, snr_db, pstn_on, expected_tier) in scenarios {
        let params = LiveAudioParams::new(false, 0.0, snr_db, pstn_on);
        let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params.clone(), false);

        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let tel = SharedTelemetry::new(
            NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
            Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
        );
        tel.set_link_state(LinkState::Handshaking);

        let (tx_a_s, tx_a_r) = bounded(8);
        let (tx_b_s, tx_b_r) = bounded(8);

        let ha = spawn_node_lifecycle(
            "vx1-a",
            false,
            NodeRole::Caller,
            1,
            "B->A",
            ModemPreset::Vx1HyperBand,
            DuplexMode::StereoSplit,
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
            "vx1-b",
            true,
            NodeRole::Answerer,
            0,
            "A->B",
            ModemPreset::Vx1HyperBand,
            DuplexMode::StereoSplit,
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
            if snap.link_state == LinkState::NoCarrier {
                panic!("V.X1 [{}] handshake failed: {:?}", name, snap.logs);
            }
            if start.elapsed() > Duration::from_secs(12) {
                panic!("V.X1 [{}] handshake timed out: {:?}", name, snap.logs);
            }
            thread::sleep(Duration::from_millis(50));
        }

        let snap_online = tel.snapshot();
        assert_eq!(
            snap_online.negotiated_vx1_tier,
            Some(expected_tier),
            "V.X1 [{}] expected tier {:?}, got {:?}; logs: {:?}",
            name,
            expected_tier,
            snap_online.negotiated_vx1_tier,
            snap_online.logs
        );

        // Send live bidirectional frames over the negotiated tier and verify CRC-OK delivery.
        let msg_a = vec![0x5Au8; 256];
        let msg_b = vec![0xA5u8; 256];
        tx_a_s
            .send(TxPacket {
                flags: FLAG_TEST,
                payload: msg_a,
            })
            .unwrap();
        tx_b_s
            .send(TxPacket {
                flags: FLAG_TEST,
                payload: msg_b,
            })
            .unwrap();

        let data_start = Instant::now();
        loop {
            let snap = tel.snapshot();
            let ok_tests = snap
                .packets
                .iter()
                .filter(|p| p.protocol == "TEST" && p.crc_ok)
                .count();
            if ok_tests >= 2 {
                break;
            }
            if data_start.elapsed() > Duration::from_secs(4) {
                panic!(
                    "V.X1 [{}] data delivery failed (tier {:?}): pkts={:?}",
                    name, snap.negotiated_vx1_tier, snap.packets
                );
            }
            thread::sleep(Duration::from_millis(40));
        }

        stop.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();
        drop(vw);
    }
}

#[test]
fn live_vx2_handshake_negotiates_1024qam_256qam_and_pstn_fallback() {
    // Test live 2-way V.X2-HS v2.0 wideband OFDM sounder + QPSK-OFDM negotiation + 1500B data!
    let scenarios: &[(&str, f32, bool, u8, u32)] = &[
        ("clean-48k-1024qam", 55.0, false, 10, 165_000),
        // Virtual Wire adds AWGN calibrated to 0.42 nominal RMS (while OFDM RMS is ~0.24, ~5 dB lower),
        // so Virtual Wire `snr_db = 36.0` gives ~31 dB effective OFDM SNR -> 256-QAM (`~125-135 kbps` net)!
        ("noisy-31db-256qam", 36.0, false, 8, 110_000),
        ("pstn-300-3400hz", 55.0, true, 6, 10_000),
    ];

    for &(name, vw_snr_db, pstn_on, min_qam_bits, min_net_bps) in scenarios {
        let params = LiveAudioParams::new(false, 0.0, vw_snr_db, pstn_on);
        let (vw, eps) = start_virtual_wire(DuplexMode::StereoSplit, params.clone(), false);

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
            "vx2-a",
            false,
            NodeRole::Caller,
            1,
            "B->A",
            ModemPreset::Vx2HyperOfdm,
            DuplexMode::StereoSplit,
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
            "vx2-b",
            true,
            NodeRole::Answerer,
            0,
            "A->B",
            ModemPreset::Vx2HyperOfdm,
            DuplexMode::StereoSplit,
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
                || start.elapsed() > Duration::from_secs(12)
            {
                panic!("V.X2 scenario '{}' handshake failed: {:?}", name, snap.logs);
            }
            thread::sleep(Duration::from_millis(40));
        }

        let snap_online = tel.snapshot();
        let prof = snap_online
            .negotiated_vx2_profile
            .expect("V.X2 profile should be locked");
        assert!(
            prof.dominant_bits_per_sc() >= min_qam_bits,
            "V.X2 '{}' negotiated {:?} (< {} b/sc), logs: {:?}",
            name,
            prof,
            min_qam_bits,
            snap_online.logs
        );
        assert!(
            prof.net_bitrate_bps() >= min_net_bps,
            "V.X2 '{}' net bitrate {} < {} bps ({:?})",
            name,
            prof.net_bitrate_bps(),
            min_net_bps,
            prof
        );
        if pstn_on {
            assert!(
                prof.subband_bits[2..].iter().all(|&b| b == 0),
                "V.X2 PSTN should shut off high subbands, got {:?}",
                prof
            );
        }

        // Send full 1500B MTU IPv4-sized frames simultaneously in BOTH directions!
        let payload_ab: Vec<u8> = (0..1500).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
        let payload_ba: Vec<u8> = (0..1500).map(|i| ((i * 59 + 13) & 0xFF) as u8).collect();
        tx_a_s
            .send(TxPacket {
                flags: FLAG_IPV4,
                payload: payload_ab,
            })
            .unwrap();
        tx_b_s
            .send(TxPacket {
                flags: FLAG_IPV4,
                payload: payload_ba,
            })
            .unwrap();

        let data_deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let snap = tel.snapshot();
            let ab_ok = snap
                .packets
                .iter()
                .any(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 1500);
            let ba_ok = snap
                .packets
                .iter()
                .any(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 1500);
            if ab_ok && ba_ok {
                break;
            }
            if Instant::now() > data_deadline {
                panic!(
                    "V.X2 '{}' ({:?}) 1500B data failed: {:?}",
                    name, prof, snap.packets
                );
            }
            thread::sleep(Duration::from_millis(25));
        }

        let snap = tel.snapshot();
        assert_eq!(snap.node_a.crc_errors, 0, "V.X2 '{}' A CRC err", name);
        assert_eq!(
            snap.node_b.as_ref().unwrap().crc_errors,
            0,
            "V.X2 '{}' B CRC err",
            name
        );

        stop.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();
        drop(vw);
    }
}
