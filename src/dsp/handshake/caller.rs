//! Caller (Originate) two-way acoustic handshake state machine across all standards.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use crate::config::{HandshakeStyle, ModemPreset, NodeRole, Vx1Tier, Vx2Profile};
use crate::dsp::fsk::{FskDemodulator, FskModulator, FskProfile};
use crate::dsp::modem::build_tx_rx_modems;
use crate::dsp::ofdm::{gen_vx2_sounder, OfdmDemodulator, OfdmModulator};
use crate::dsp::SAMPLE_RATE;
use crate::telemetry::SharedTelemetry;

use super::detectors::{block_matches_dual_tone, block_matches_single_tone};
use super::io::HandshakeIo;
use super::signals::{
    append_silence, gen_broadband_trn, gen_broadband_trn_for_session, gen_dial_sequence,
    gen_dtmf_string_with_modifiers, gen_single_tone, gen_v22bis_s1, gen_v34_l1_l2_comb,
    gen_vx1_chirp, gen_vx1_wake, gen_vx1_wideband_comb, gen_vx2_wake, DialOptions,
};
use super::{resolve_handshake_mode, HandshakeMode, HandshakeOutcome, DIAL_NUMBER};

/// Execute the real **Caller (Originate)** two-way over-audio handshake state machine
/// using default USA DTMF dialing options.
#[allow(clippy::too_many_arguments, dead_code)]
pub fn run_caller_handshake(
    preset: ModemPreset,
    style: HandshakeStyle,
    dial_number: &str,
    dtmf_duration_ms: u32,
    echo_blank_ms: u64,
    tx: &mut ringbuf::HeapProd<f32>,
    rx: &mut ringbuf::HeapCons<f32>,
    rx_channel_idx: usize,
    telemetry: &SharedTelemetry,
    stop: &Arc<AtomicBool>,
    wait_answer_timeout: Duration,
) -> Result<HandshakeOutcome, String> {
    run_caller_handshake_with_dial_opts(
        preset,
        style,
        dial_number,
        dtmf_duration_ms,
        DialOptions::default(),
        echo_blank_ms,
        tx,
        rx,
        rx_channel_idx,
        telemetry,
        stop,
        wait_answer_timeout,
    )
}

/// Execute the real **Caller (Originate)** two-way over-audio handshake state machine
/// with configurable regional tones, pulse/DTMF dialing, and `S8` comma pause (`DialOptions`).
#[allow(clippy::too_many_arguments)]
pub fn run_caller_handshake_with_dial_opts(
    preset: ModemPreset,
    style: HandshakeStyle,
    dial_number: &str,
    dtmf_duration_ms: u32,
    dial_opts: DialOptions,
    echo_blank_ms: u64,
    tx: &mut ringbuf::HeapProd<f32>,
    rx: &mut ringbuf::HeapCons<f32>,
    rx_channel_idx: usize,
    telemetry: &SharedTelemetry,
    stop: &Arc<AtomicBool>,
    wait_answer_timeout: Duration,
) -> Result<HandshakeOutcome, String> {
    let mode = resolve_handshake_mode(style, preset);
    let mut io = HandshakeIo {
        tx,
        rx,
        rx_channel_idx,
        is_node_b: false,
        echo_blank_ms,
        telemetry,
        stop,
    };

    // Step 0: Regional dial tone + DTMF (`ATDT`) or 10 PPS rotary pulse dialing (`ATDP`).
    let effective_num = if dial_number.trim().is_empty() {
        DIAL_NUMBER
    } else {
        dial_number.trim()
    };
    let dial_mode_tag = if dial_opts.pulse_dial { "PULSE" } else { "DTMF" };
    telemetry.set_handshake_stage(format!("{} {}", dial_mode_tag, effective_num));
    telemetry.push_log(format!(
        "Caller: Dialing {} ({}, {}, {:?} handshake for {})...",
        effective_num,
        dial_mode_tag,
        dial_opts.region.label(),
        mode,
        preset.label()
    ));
    let mut dial_audio = gen_dial_sequence(effective_num, dtmf_duration_ms, dial_opts);
    if dial_opts.pulse_dial {
        // Brief central-office in-band ring-in signaling pulse so acoustic Answerers listening for
        // DTMF call-setup reliably pick up rotary ATDP calls too.
        dial_audio.extend_from_slice(&gen_dtmf_string_with_modifiers("1", 70, 30, 0, 0.44));
    }
    if !io.tx_and_drain(&dial_audio) {
        return Err("Aborted during dialing".to_string());
    }

    match mode {
        HandshakeMode::LegacyFsk => {
            let ans_freq = if preset == ModemPreset::Bell103 {
                2225.0
            } else {
                2100.0
            };
            telemetry.set_handshake_stage(format!("Wait Answer ({:.0} Hz)", ans_freq));
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_single_tone(b, ans_freq, 0.35)
            })
            .map_err(|_| format!("No {:.0} Hz answer tone detected", ans_freq))?;
            telemetry.push_log(format!("Caller: Detected {:.0} Hz answer tone", ans_freq));
            // Wait for Answerer's 850 ms answer tone + post-TX echo blanking to finish before sending CM.
            if !io.sleep_and_drain(840 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Exchange live FSK CM/JM confirmation frames.
            telemetry.set_handshake_stage(format!("FSK Sync ({})", preset.label()));
            let mut fsk_tx = FskModulator::new(FskProfile::for_standard(preset, false));
            let mut fsk_rx = FskDemodulator::new(FskProfile::for_standard(preset, true));
            let cm_text = format!("V.8 CM {:?}", preset);

            let mut got_jm = false;
            for attempt in 0..2 {
                if !io.send_ctrl_frame(&mut fsk_tx, &cm_text) {
                    return Err("Aborted".to_string());
                }
                let wait = if preset.bitrate_bps() <= 300 {
                    Duration::from_millis(4500 + io.echo_blank_ms * 2)
                } else {
                    Duration::from_millis(2500 + io.echo_blank_ms * 2)
                };
                if let Ok(jm) = io.recv_ctrl_frame(&mut fsk_rx, "B -> A", wait) {
                    telemetry.push_log(format!("Caller: RX {}", jm));
                    got_jm = true;
                    break;
                }
                if attempt == 0 {
                    telemetry.push_log("Caller: Retrying FSK handshake frame...");
                }
            }
            if !got_jm {
                return Err("FSK handshake ACK timed out".to_string());
            }
            let _ = io.sleep_and_drain(120);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::V22bis => {
            telemetry.set_handshake_stage("Wait V.25 ANS (2100 Hz)");
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_single_tone(b, 2100.0, 0.35)
            })
            .map_err(|_| "No 2100 Hz V.25 answer tone detected".to_string())?;
            telemetry.push_log("Caller: Detected V.25 ANS (2100 Hz)");

            // Detect Answerer's USB1 (2400 Hz + 1800 Hz guard tone).
            telemetry.set_handshake_stage("Wait V.22bis USB1 (2400+1800 Hz)");
            io.wait_for_blocks(960, 3, Duration::from_secs(3), |b| {
                block_matches_dual_tone(b, 2400.0, 1800.0, 0.14)
            })
            .map_err(|_| "No V.22bis USB1 (2400+1800 Hz) detected".to_string())?;
            telemetry.push_log("Caller: Detected V.22bis USB1 (2400 Hz + 1800 Hz guard)");
            // Wait for Answerer's 580 ms USB1 + post-TX echo blanking to complete.
            if !io.sleep_and_drain(560 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Send S1 (1200 Hz double-dibit 00/11) + live V.22 1200 Hz CM frame.
            telemetry.set_handshake_stage("V.22bis S1 -> SB1");
            let s1 = gen_v22bis_s1(0.14, false);
            if !io.tx_and_drain(&s1) {
                return Err("Aborted".to_string());
            }
            let (mut tx_m, mut rx_m) = build_tx_rx_modems(ModemPreset::V22, NodeRole::Caller);
            let cm = format!("V.22bis S1/CM [{}]", preset.label());
            if !io.send_ctrl_frame(tx_m.as_mut(), &cm) {
                return Err("Aborted".to_string());
            }
            let jm = io
                .recv_ctrl_frame(
                    rx_m.as_mut(),
                    "B -> A",
                    Duration::from_millis(2600 + io.echo_blank_ms * 3),
                )
                .map_err(|_| "V.22bis JM/SB1 response timed out".to_string())?;
            telemetry.push_log(format!("Caller: RX {}", jm));

            // Transmit SB1 scrambled 1s RRC training.
            telemetry.set_handshake_stage("V.22bis SB1 Training");
            let sb1 = gen_broadband_trn(preset, NodeRole::Caller);
            let _ = io.tx_and_drain(&sb1);
            let _ = io.sleep_and_drain(150);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::V32 => {
            telemetry.set_handshake_stage("Wait V.25 ANS (2100 Hz)");
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_single_tone(b, 2100.0, 0.35)
            })
            .map_err(|_| "No 2100 Hz V.25 answer tone detected".to_string())?;
            telemetry.push_log("Caller: Detected V.25 ANS (2100 Hz)");
            // Wait for Answerer's 900 ms ANS + post-TX echo blanking to finish before sending AA.
            if !io.sleep_and_drain(880 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Transmit AA (1800 Hz) and listen for Answerer's AC (600 + 3000 Hz dual-tone).
            telemetry.set_handshake_stage("V.32 AA (1800) -> AC (600+3000)");
            let aa = gen_single_tone(1800.0, if io.echo_blank_ms > 0 { 0.48 } else { 0.34 }, 0.44);
            if !io.tx_and_drain(&aa) {
                return Err("Aborted".to_string());
            }
            io.wait_for_blocks(960, 3, Duration::from_secs(4), |b| {
                block_matches_dual_tone(b, 600.0, 3000.0, 0.16)
            })
            .map_err(|_| "No V.32 AC (600+3000 Hz) detected".to_string())?;
            telemetry.push_log("Caller: Detected V.32 AC (600 + 3000 Hz)");
            // Wait for Answerer's 550 ms AC + post-TX echo blanking before sending R1/R2.
            if !io.sleep_and_drain(540 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Live V.32 R1/R2 -> R3/E rate negotiation over V.32 4800 QPSK.
            telemetry.set_handshake_stage("V.32 R1/R2 -> R3/E");
            let (mut tx_m, mut rx_m) = build_tx_rx_modems(ModemPreset::V32_4800, NodeRole::Caller);
            let r1 = format!("V.32 R1/R2 [{}]", preset.label());
            if !io.send_ctrl_frame(tx_m.as_mut(), &r1) {
                return Err("Aborted".to_string());
            }
            let r3 = io
                .recv_ctrl_frame(
                    rx_m.as_mut(),
                    "B -> A",
                    Duration::from_millis(2400 + io.echo_blank_ms * 2),
                )
                .map_err(|_| "V.32 R3/E rate ack timed out".to_string())?;
            telemetry.push_log(format!("Caller: RX {}", r3));

            telemetry.set_handshake_stage("V.32 TRN / B1 Training");
            let trn = gen_broadband_trn(preset, NodeRole::Caller);
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(150);
            Ok(HandshakeOutcome::default())
        }

        HandshakeMode::ClassicV8V34 => {
            // Phase 1: Wait for Answerer's V.8 ANSam (2100 Hz, 15 Hz AM, 450 ms phase flips).
            telemetry.set_handshake_stage("Wait V.8 ANSam (2100 Hz)");
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_single_tone(b, 2100.0, 0.30)
            })
            .map_err(|_| "No V.8 ANSam (2100 Hz) answer tone detected".to_string())?;
            telemetry.push_log("Caller: Detected V.8 ANSam (2100 Hz, 15 Hz AM)");
            // Wait for Answerer's 1.25 s ANSam + post-TX echo blanking to complete before V.21 CM.
            if !io.sleep_and_drain(1220 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Phase 2: Live ITU-T V.8 CM -> JM over real V.21 300 bps FSK!
            telemetry.set_handshake_stage("V.8 CM/JM (V.21 300 bps)");
            let mut v21_tx = FskModulator::new(FskProfile::for_standard(ModemPreset::V21, false));
            let mut v21_rx = FskDemodulator::new(FskProfile::for_standard(ModemPreset::V21, true));
            let cm = format!("V.8 CM {:?}", preset);

            let mut negotiated = false;
            for attempt in 0..2 {
                if !io.send_ctrl_frame(&mut v21_tx, &cm) {
                    return Err("Aborted".to_string());
                }
                if let Ok(jm) = io.recv_ctrl_frame(
                    &mut v21_rx,
                    "B -> A",
                    Duration::from_millis(4400 + io.echo_blank_ms * 2),
                ) {
                    telemetry.push_log(format!("Caller: RX {}", jm));
                    negotiated = true;
                    break;
                }
                if attempt == 0 {
                    telemetry.push_log("Caller: Retrying V.8 CM (V.21 300 bps)...");
                }
            }
            if !negotiated {
                return Err("V.8 JM negotiation timed out".to_string());
            }

            // Phase 3: ITU-T V.34 Line Probing (Tone B 1200 Hz + L1/L2 21-tone 150 Hz comb "BONG-BONG").
            telemetry.set_handshake_stage("V.34 L1/L2 Line Probe");
            let mut probe_tx = gen_single_tone(1200.0, 0.11, 0.42);
            probe_tx.extend_from_slice(&gen_v34_l1_l2_comb(0.16, 0.34));
            if !io.tx_and_drain(&probe_tx) {
                return Err("Aborted".to_string());
            }

            // Listen for Answerer's Tone A + L1/L2 comb and measure real reverse-path SNR!
            let snr_db = io.wait_for_v34_comb(Duration::from_millis(4500))?;
            telemetry.push_log(format!(
                "Caller: V.34 L1/L2 Probe (B->A) measured SNR = {:.1} dB",
                snr_db
            ));
            telemetry.update_node(false, |n| n.measured_snr_db = Some(snr_db));
            if !io.sleep_and_drain(220) {
                return Err("Aborted".to_string());
            }

            // Phase 4: Broadband RRC equalizer & scrambler training (TRN).
            telemetry.set_handshake_stage("V.34 TRN Equalizer");
            let trn = gen_broadband_trn(preset, NodeRole::Caller);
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
            // Phase 0: Send futuristic X-WAKE triad and wait for X-ANS (2.1 + 6.3 kHz, or 2.1 kHz on PSTN).
            telemetry.set_handshake_stage("V.X1 X-WAKE -> Wait X-ANS");
            let wake = gen_vx1_wake();
            if !io.tx_and_drain(&wake) {
                return Err("Aborted".to_string());
            }
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_dual_tone(b, 2100.0, 6300.0, 0.14)
                    || block_matches_single_tone(b, 2100.0, 0.34)
            })
            .map_err(|_| "No V.X1 X-ANS answer beacon detected".to_string())?;
            telemetry.push_log("Caller: Detected V.X1 X-ANS beacon (2.1+6.3 kHz)");
            if !io.sleep_and_drain(580 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Phase 1 & 2: Transmit 300 Hz -> 20 kHz sonar chirp + 31-tone Schroeder comb probe.
            telemetry.set_handshake_stage("V.X1 X-CHIRP + 31-Tone Probe");
            let mut probe_tx = gen_vx1_chirp(0.32);
            append_silence(&mut probe_tx, 0.04, SAMPLE_RATE as f32);
            probe_tx.extend_from_slice(&gen_vx1_wideband_comb(0.38));
            if !io.tx_and_drain(&probe_tx) {
                return Err("Aborted".to_string());
            }

            // Receive Answerer's reverse-path 31-tone comb probe and analyze 4-subband quality.
            let ba = io.wait_for_vx1_comb(Duration::from_millis(4500))?;
            let ba_tier = ba.recommended_tier();
            telemetry.push_log(format!(
                "Caller: V.X1 Probe (B->A) SNR={:.1}dB [L:{:.0} M:{:.0} U:{:.0} X:{:.0}] fmax={:.1}kHz -> {}",
                ba.overall_snr_db,
                ba.snr_low_db,
                ba.snr_mid_db,
                ba.snr_upper_db,
                ba.snr_ultra_db,
                ba.fmax_hz / 1000.0,
                ba_tier.code()
            ));
            telemetry.update_node(false, |n| {
                n.measured_snr_db = Some(ba.overall_snr_db);
                n.measured_fmax_hz = Some(ba.fmax_hz);
            });
            if !io.sleep_and_drain(240 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Phase 3: Fast 4800 bps QPSK rate lock (`X-NEG`) so even PSTN-filtered lines negotiate cleanly.
            telemetry.set_handshake_stage("V.X1 X-NEG Rate Lock");
            let (mut neg_tx, mut neg_rx) = build_tx_rx_modems(ModemPreset::V32_4800, NodeRole::Caller);
            let req = format!(
                "VX1/1.0 P {:.1} {:.0} {}",
                ba.overall_snr_db,
                ba.fmax_hz,
                ba_tier.code()
            );

            let mut locked_tier: Option<Vx1Tier> = None;
            for attempt in 0..2 {
                if !io.send_ctrl_frame(neg_tx.as_mut(), &req) {
                    return Err("Aborted".to_string());
                }
                if let Ok(reply) =
                    io.recv_ctrl_frame(neg_rx.as_mut(), "B -> A", Duration::from_millis(2200))
                {
                    telemetry.push_log(format!("Caller: RX {}", reply));
                    locked_tier = reply
                        .split_whitespace()
                        .last()
                        .and_then(Vx1Tier::from_code);
                    if locked_tier.is_some() {
                        break;
                    }
                }
                if attempt == 0 {
                    telemetry.push_log("Caller: Retrying V.X1 X-NEG lock frame...");
                }
            }
            let tier = locked_tier.ok_or_else(|| "V.X1 X-NEG rate lock timed out".to_string())?;

            // Phase 4: Wideband RRC equalizer training burst at the negotiated gear tier.
            telemetry.set_handshake_stage(format!("V.X1 X-TRN ({})", tier.label()));
            let trn = gen_broadband_trn_for_session(preset, NodeRole::Caller, Some(tier), None);
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(140);

            Ok(HandshakeOutcome {
                measured_snr_db: Some(ba.overall_snr_db),
                measured_fmax_hz: Some(ba.fmax_hz),
                negotiated_vx1_tier: Some(tier),
                negotiated_vx2_profile: None,
            })
        }

        HandshakeMode::Vx2HyperOfdm => {
            // Phase 0: Send futuristic X2-WAKE 4-note harmonic sequence and detect X2-ANS beacon.
            telemetry.set_handshake_stage("V.X2 X2-WAKE -> Wait X2-ANS");
            let wake = gen_vx2_wake();
            if !io.tx_and_drain(&wake) {
                return Err("Aborted".to_string());
            }
            io.wait_for_blocks(960, 3, wait_answer_timeout, |b| {
                block_matches_dual_tone(b, 2100.0, 8400.0, 0.14)
                    || block_matches_single_tone(b, 2100.0, 0.34)
            })
            .map_err(|_| "No V.X2 X2-ANS answer beacon detected".to_string())?;
            telemetry.push_log("Caller: Detected V.X2 X2-ANS beacon (2.1+8.4 kHz)");
            if !io.sleep_and_drain(540 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Phase 1: Transmit 0.3-20 kHz sonar sweep + 8-symbol 228-tone OFDM wideband sounder.
            telemetry.set_handshake_stage("V.X2 228-Tone OFDM Sounder");
            let mut probe_tx = gen_vx1_chirp(0.24);
            append_silence(&mut probe_tx, 0.04, SAMPLE_RATE as f32);
            probe_tx.extend_from_slice(&gen_vx2_sounder());
            append_silence(&mut probe_tx, 0.04, SAMPLE_RATE as f32);
            if !io.tx_and_drain(&probe_tx) {
                return Err("Aborted".to_string());
            }

            // Measure reverse-path (B->A) 8-subband SNR and bit-loading recommendation.
            let ba = io.wait_for_vx2_sounder(Duration::from_millis(4500))?;
            let ba_prof = ba.recommended_profile();
            telemetry.push_log(format!(
                "Caller: V.X2 Sounder (B->A) SNR={:.1}dB fmax={:.1}kHz -> {} ({})",
                ba.overall_snr_db,
                ba.fmax_hz / 1000.0,
                ba_prof.label(),
                ba_prof.encode_compact()
            ));
            telemetry.update_node(false, |n| {
                n.measured_snr_db = Some(ba.overall_snr_db);
                n.measured_fmax_hz = Some(ba.fmax_hz);
            });
            if !io.sleep_and_drain(180 + io.echo_blank_ms) {
                return Err("Aborted".to_string());
            }

            // Phase 2: Exchange 8-subband bit-loading profile over ultra-robust SB0 QPSK-OFDM + LDPC 3/4.
            telemetry.set_handshake_stage("V.X2 X2-NEG Bit-Loading Lock");
            let ctrl_prof = Vx2Profile::robust_control(false);
            let mut neg_tx = OfdmModulator::new(ctrl_prof);
            let mut neg_rx = OfdmDemodulator::new(ctrl_prof);
            let req = format!("VX2/2.0 P {}", ba_prof.encode_compact());

            let mut locked_prof: Option<Vx2Profile> = None;
            for attempt in 0..2 {
                if !io.send_ctrl_frame(&mut neg_tx, &req) {
                    return Err("Aborted".to_string());
                }
                if let Ok(reply) = io.recv_ctrl_frame(
                    &mut neg_rx,
                    "B -> A",
                    Duration::from_millis(2400 + io.echo_blank_ms * 2),
                ) {
                    telemetry.push_log(format!("Caller: RX {}", reply));
                    locked_prof = reply
                        .split_whitespace()
                        .last()
                        .and_then(Vx2Profile::decode_compact);
                    if locked_prof.is_some() {
                        break;
                    }
                }
                if attempt == 0 {
                    telemetry.push_log("Caller: Retrying V.X2 X2-NEG frame...");
                }
            }
            let profile =
                locked_prof.ok_or_else(|| "V.X2 X2-NEG bit-loading lock timed out".to_string())?;

            // Phase 3: Full-rate OFDM training burst at negotiated bit-loading & LDPC rate.
            telemetry.set_handshake_stage(format!("V.X2 X2-TRN ({})", profile.label()));
            let trn = gen_broadband_trn_for_session(preset, NodeRole::Caller, None, Some(profile));
            let _ = io.tx_and_drain(&trn);
            let _ = io.sleep_and_drain(140);

            Ok(HandshakeOutcome {
                measured_snr_db: Some(ba.overall_snr_db),
                measured_fmax_hz: Some(ba.fmax_hz),
                negotiated_vx1_tier: None,
                negotiated_vx2_profile: Some(profile),
            })
        }
    }
}
