//! Answerer (Callee) two-way acoustic handshake state machine across all standards.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use crate::config::{HandshakeStyle, ModemPreset, NodeRole, Vx1Tier, Vx2Profile};
use crate::dsp::fsk::{FskDemodulator, FskModulator, FskProfile};
use crate::dsp::modem::build_tx_rx_modems;
use crate::dsp::ofdm::{gen_vx2_sounder, OfdmDemodulator, OfdmModulator};
use crate::dsp::SAMPLE_RATE;
use crate::telemetry::SharedTelemetry;

use super::detectors::{block_matches_dtmf, block_matches_single_tone};
use super::io::HandshakeIo;
use super::signals::{
    append_silence, gen_ansam, gen_broadband_trn, gen_broadband_trn_for_session, gen_dual_tone,
    gen_ringback, gen_single_tone, gen_v22bis_s1, gen_v22bis_usb1, gen_v34_l1_l2_comb,
    gen_vx1_answer_beacon, gen_vx1_chirp, gen_vx1_wideband_comb, gen_vx2_answer_beacon,
};
use super::{resolve_handshake_mode, HandshakeMode, HandshakeOutcome};

/// Execute the real **Answerer (Callee)** two-way over-audio handshake state machine.
#[allow(clippy::too_many_arguments)]
pub fn run_answerer_handshake(
    preset: ModemPreset,
    style: HandshakeStyle,
    echo_blank_ms: u64,
    tx: &mut ringbuf::HeapProd<f32>,
    rx: &mut ringbuf::HeapCons<f32>,
    rx_channel_idx: usize,
    is_node_b: bool,
    telemetry: &SharedTelemetry,
    stop: &Arc<AtomicBool>,
    wait_ring_timeout: Duration,
) -> Result<HandshakeOutcome, String> {
    let mode = resolve_handshake_mode(style, preset);
    let mut io = HandshakeIo {
        tx,
        rx,
        rx_channel_idx,
        is_node_b,
        echo_blank_ms,
        telemetry,
        stop,
    };

    // Step 0: Listen on the line for Caller's DTMF dialing tones.
    io.wait_for_blocks(960, 2, wait_ring_timeout, block_matches_dtmf)
        .map_err(|_| "No incoming DTMF call detected".to_string())?;
    telemetry.push_log("Answerer: Incoming DTMF call detected, answering line...");

    // Wait for Caller's remaining DTMF digits to finish (~1.05 s) before ringing back.
    if !io.sleep_and_drain(1050) {
        return Err("Aborted".to_string());
    }
    let ring = gen_ringback();
    if !io.tx_and_drain(&ring) {
        return Err("Aborted".to_string());
    }

    match mode {
        HandshakeMode::LegacyFsk => {
            let ans_freq = if preset == ModemPreset::Bell103 {
                2225.0
            } else {
                2100.0
            };
            let ans = gen_single_tone(ans_freq, 0.85, 0.44);
            if !io.tx_and_drain(&ans) {
                return Err("Aborted".to_string());
            }

            let mut fsk_rx = FskDemodulator::new(FskProfile::for_standard(preset, false));
            let mut fsk_tx = FskModulator::new(FskProfile::for_standard(preset, true));
            let cm = io
                .recv_ctrl_frame(
                    &mut fsk_rx,
                    "A -> B",
                    Duration::from_millis(5200 + io.echo_blank_ms * 2),
                )
                .map_err(|_| "Timed out waiting for Caller FSK CM".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", cm));

            let jm = format!("V.8 JM {:?}", preset);
            if !io.send_ctrl_frame(&mut fsk_tx, &jm) {
                return Err("Aborted".to_string());
            }
            let _ = io.sleep_and_drain(120);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::V22bis => {
            // V.25 2100 Hz ANS -> 75 ms silence -> USB1 (2400 + 1800 Hz guard tone).
            let mut ans_usb1 = gen_ansam(0.80, false, false);
            append_silence(&mut ans_usb1, 0.075, SAMPLE_RATE as f32);
            ans_usb1.extend_from_slice(&gen_v22bis_usb1(0.58));
            if !io.tx_and_drain(&ans_usb1) {
                return Err("Aborted".to_string());
            }

            let (mut tx_m, mut rx_m) = build_tx_rx_modems(ModemPreset::V22, NodeRole::Answerer);
            let cm = io
                .recv_ctrl_frame(
                    rx_m.as_mut(),
                    "A -> B",
                    Duration::from_millis(4200 + io.echo_blank_ms * 2),
                )
                .map_err(|_| "Timed out waiting for Caller V.22bis S1/CM".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", cm));

            let s1 = gen_v22bis_s1(0.14, true);
            if !io.tx_and_drain(&s1) {
                return Err("Aborted".to_string());
            }
            let jm = format!("V.22bis S1/JM [{}]", preset.label());
            if !io.send_ctrl_frame(tx_m.as_mut(), &jm) {
                return Err("Aborted".to_string());
            }

            let sb1 = gen_broadband_trn(preset, NodeRole::Answerer);
            let _ = io.tx_and_drain(&sb1);
            let _ = io.sleep_and_drain(150);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::V32 => {
            // V.25 2100 Hz ANS with 450 ms phase reversals.
            let ans = gen_ansam(0.90, false, true);
            if !io.tx_and_drain(&ans) {
                return Err("Aborted".to_string());
            }

            // Detect Caller's AA (1800 Hz), reply with classic AC (600 + 3000 Hz dual-tone).
            io.wait_for_blocks(
                960,
                3,
                Duration::from_millis(4200 + io.echo_blank_ms * 2),
                |b| block_matches_single_tone(b, 1800.0, 0.35),
            )
            .map_err(|_| "No V.32 AA (1800 Hz) detected from Caller".to_string())?;
            telemetry.push_log("Answerer: Detected V.32 AA (1800 Hz), sending AC (600+3000 Hz)");
            // In echo-blanked mono mode, wait for Caller's remaining 480 ms AA + echo blank tail before sending AC.
            if io.echo_blank_ms > 0 && !io.sleep_and_drain(440 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            let ac = gen_dual_tone(600.0, 3000.0, 0.55, 0.44);
            if !io.tx_and_drain(&ac) {
                return Err("Aborted".to_string());
            }

            let (mut tx_m, mut rx_m) = build_tx_rx_modems(ModemPreset::V32_4800, NodeRole::Answerer);
            let r1 = io
                .recv_ctrl_frame(
                    rx_m.as_mut(),
                    "A -> B",
                    Duration::from_millis(4000 + io.echo_blank_ms * 2),
                )
                .map_err(|_| "Timed out waiting for V.32 R1/R2".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", r1));

            let r3 = format!("V.32 R3/E [{}]", preset.label());
            if !io.send_ctrl_frame(tx_m.as_mut(), &r3) {
                return Err("Aborted".to_string());
            }

            let trn = gen_broadband_trn(preset, NodeRole::Answerer);
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(150);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::ClassicV8V34 => {
            // Phase 1: Transmit V.8 ANSam (2100 Hz, 15 Hz AM, 450 ms 180° phase flips, 1.25 s).
            telemetry.push_log("Answerer: TX V.8 ANSam (2100 Hz, 15 Hz AM, 450 ms flips)");
            let ansam = gen_ansam(1.25, true, true);
            if !io.tx_and_drain(&ansam) {
                return Err("Aborted".to_string());
            }

            // Phase 2: Demodulate Caller's real V.8 CM (V.21 300 bps low band) and reply with JM!
            let mut v21_rx = FskDemodulator::new(FskProfile::for_standard(ModemPreset::V21, false));
            let mut v21_tx = FskModulator::new(FskProfile::for_standard(ModemPreset::V21, true));
            // Allow full headroom for Caller's initial V.8 CM (~1.1 s) + 4.4 s wait + retry (~1.1 s).
            let cm = io
                .recv_ctrl_frame(
                    &mut v21_rx,
                    "A -> B",
                    Duration::from_millis(8500 + io.echo_blank_ms * 2),
                )
                .map_err(|_| "Timed out waiting for V.8 CM (V.21 300 bps)".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", cm));

            let jm = format!("V.8 JM {:?}", preset);
            if !io.send_ctrl_frame(&mut v21_tx, &jm) {
                return Err("Aborted".to_string());
            }

            // Phase 3: Measure Caller's V.34 L1/L2 21-tone comb SNR, then transmit Tone A + L1/L2 back!
            let snr_db = io.wait_for_v34_comb(Duration::from_millis(4500))?;
            telemetry.push_log(format!(
                "Answerer: V.34 L1/L2 Probe (A->B) measured SNR = {:.1} dB",
                snr_db
            ));
            telemetry.update_node(is_node_b, |n| n.measured_snr_db = Some(snr_db));
            if !io.sleep_and_drain(180) {
                return Err("Aborted".to_string());
            }

            let mut probe_tx = gen_single_tone(2400.0, 0.11, 0.42);
            probe_tx.extend_from_slice(&gen_v34_l1_l2_comb(0.16, 0.34));
            if !io.tx_and_drain(&probe_tx) {
                return Err("Aborted".to_string());
            }

            // Phase 4: Broadband RRC equalizer & scrambler training (TRN).
            let trn = gen_broadband_trn(preset, NodeRole::Answerer);
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(160);

            Ok(HandshakeOutcome {
                measured_snr_db: Some(snr_db),
                measured_fmax_hz: Some(3_400.0),
                negotiated_vx1_tier: None,
                negotiated_vx2_profile: None,
            })
        }

        HandshakeMode::Vx1HyperBand => {
            // Phase 0: Send V.X1 dual-harmonic X-ANS beacon (2100 + 6300 Hz shimmer).
            telemetry.push_log("Answerer: TX V.X1 X-ANS beacon (2.1 + 6.3 kHz)");
            let beacon = gen_vx1_answer_beacon(0.62);
            if !io.tx_and_drain(&beacon) {
                return Err("Aborted".to_string());
            }

            // Phase 1 & 2: Receive Caller's X-CHIRP + 31-tone Schroeder comb and measure A->B quality.
            let ab = io.wait_for_vx1_comb(Duration::from_millis(4500))?;
            let ab_tier = ab.recommended_tier();
            telemetry.push_log(format!(
                "Answerer: V.X1 Probe (A->B) SNR={:.1}dB [L:{:.0} M:{:.0} U:{:.0} X:{:.0}] fmax={:.1}kHz -> {}",
                ab.overall_snr_db,
                ab.snr_low_db,
                ab.snr_mid_db,
                ab.snr_upper_db,
                ab.snr_ultra_db,
                ab.fmax_hz / 1000.0,
                ab_tier.code()
            ));
            telemetry.update_node(is_node_b, |n| {
                n.measured_snr_db = Some(ab.overall_snr_db);
                n.measured_fmax_hz = Some(ab.fmax_hz);
            });
            if !io.sleep_and_drain(180) {
                return Err("Aborted".to_string());
            }

            // Transmit Answerer's reverse-path 31-tone comb probe (B->A).
            let mut probe_tx = gen_vx1_chirp(0.18);
            append_silence(&mut probe_tx, 0.03, SAMPLE_RATE as f32);
            probe_tx.extend_from_slice(&gen_vx1_wideband_comb(0.38));
            if !io.tx_and_drain(&probe_tx) {
                return Err("Aborted".to_string());
            }

            // Phase 3: Receive Caller's X-NEG probe summary over 4800 bps QPSK and lock mutual tier.
            let (mut neg_tx, mut neg_rx) =
                build_tx_rx_modems(ModemPreset::V32_4800, NodeRole::Answerer);
            let req = io
                .recv_ctrl_frame(neg_rx.as_mut(), "A -> B", Duration::from_secs(4))
                .map_err(|_| "Timed out waiting for Caller V.X1 X-NEG frame".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", req));

            let peer_tier = req
                .split_whitespace()
                .last()
                .and_then(Vx1Tier::from_code)
                .unwrap_or(ab_tier);
            let final_tier = ab_tier.min(peer_tier);

            let lock_msg = format!("VX1/1.0 L {}", final_tier.code());
            if io.echo_blank_ms > 0 && !io.sleep_and_drain(io.echo_blank_ms + 40) {
                return Err("Aborted".to_string());
            }
            if !io.send_ctrl_frame(neg_tx.as_mut(), &lock_msg) {
                return Err("Aborted".to_string());
            }
            telemetry.push_log(format!(
                "Answerer: V.X1 Rate Locked -> {} ({} bps)",
                final_tier.label(),
                final_tier.bitrate_bps()
            ));

            // Phase 4: Wideband RRC equalizer training burst at the negotiated gear tier.
            let trn =
                gen_broadband_trn_for_session(preset, NodeRole::Answerer, Some(final_tier), None);
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(140);

            Ok(HandshakeOutcome {
                measured_snr_db: Some(ab.overall_snr_db),
                measured_fmax_hz: Some(ab.fmax_hz),
                negotiated_vx1_tier: Some(final_tier),
                negotiated_vx2_profile: None,
            })
        }

        HandshakeMode::Vx2HyperOfdm => {
            // Phase 0: Send V.X2 dual-harmonic X2-ANS beacon (2100 + 8400 Hz shimmer).
            telemetry.push_log("Answerer: TX V.X2 X2-ANS beacon (2.1 + 8.4 kHz)");
            let beacon = gen_vx2_answer_beacon(0.58);
            if !io.tx_and_drain(&beacon) {
                return Err("Aborted".to_string());
            }

            // Phase 1: Receive Caller's 228-tone OFDM wideband sounder and measure A->B 8-subband SNR.
            let ab = io.wait_for_vx2_sounder(Duration::from_millis(4500))?;
            let ab_prof = ab.recommended_profile();
            telemetry.push_log(format!(
                "Answerer: V.X2 Sounder (A->B) SNR={:.1}dB fmax={:.1}kHz -> {} ({})",
                ab.overall_snr_db,
                ab.fmax_hz / 1000.0,
                ab_prof.label(),
                ab_prof.encode_compact()
            ));
            telemetry.update_node(is_node_b, |n| {
                n.measured_snr_db = Some(ab.overall_snr_db);
                n.measured_fmax_hz = Some(ab.fmax_hz);
            });
            if !io.sleep_and_drain(160 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Transmit Answerer's reverse-path 228-tone OFDM wideband sounder (B->A).
            let mut probe_tx = gen_vx1_chirp(0.16);
            append_silence(&mut probe_tx, 0.03, SAMPLE_RATE as f32);
            probe_tx.extend_from_slice(&gen_vx2_sounder());
            append_silence(&mut probe_tx, 0.04, SAMPLE_RATE as f32);
            if !io.tx_and_drain(&probe_tx) {
                return Err("Aborted".to_string());
            }

            // Phase 2: Negotiate symmetric per-subband bit-loading over robust SB0 QPSK-OFDM + LDPC 3/4.
            let ctrl_prof = Vx2Profile::robust_control(false);
            let mut neg_tx = OfdmModulator::new(ctrl_prof);
            let mut neg_rx = OfdmDemodulator::new(ctrl_prof);
            let req = io
                .recv_ctrl_frame(&mut neg_rx, "A -> B", Duration::from_secs(4))
                .map_err(|_| "Timed out waiting for Caller V.X2 X2-NEG frame".to_string())?;
            telemetry.push_log(format!("Answerer: RX {}", req));

            let peer_prof = req
                .split_whitespace()
                .last()
                .and_then(Vx2Profile::decode_compact)
                .unwrap_or(ab_prof);
            let final_prof = ab_prof.intersect(peer_prof);

            let lock_msg = format!("VX2/2.0 L {}", final_prof.encode_compact());
            if io.echo_blank_ms > 0 && !io.sleep_and_drain(io.echo_blank_ms + 40) {
                return Err("Aborted".to_string());
            }
            if !io.send_ctrl_frame(&mut neg_tx, &lock_msg) {
                return Err("Aborted".to_string());
            }
            telemetry.push_log(format!(
                "Answerer: V.X2 Bit-Loading Locked -> {} (net {} bps / raw {} bps | CP={})",
                final_prof.label(),
                final_prof.net_bitrate_bps(),
                final_prof.raw_bitrate_bps(),
                final_prof.cp_len
            ));

            // Phase 3: Full-rate OFDM training burst at negotiated bit-loading & LDPC rate.
            let trn =
                gen_broadband_trn_for_session(preset, NodeRole::Answerer, None, Some(final_prof));
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(140);

            Ok(HandshakeOutcome {
                measured_snr_db: Some(ab.overall_snr_db),
                measured_fmax_hz: Some(ab.fmax_hz),
                negotiated_vx1_tier: None,
                negotiated_vx2_profile: Some(final_prof),
            })
        }
    }
}
