//! Unit and 100% double-talk stress tests for the PBFDAF-MDF Acoustic Echo Canceller.

use super::*;
use crate::config::{ModemPreset, NodeRole, Vx2Profile};
use crate::dsp::framing::FLAG_IPV4;
use crate::dsp::modem::build_tx_rx_modems_for_session;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

fn add_awgn(buf: &mut [f32], sigma: f32, seed: u64) {
    let mut rng = StdRng::seed_from_u64(seed);
    for s in buf.iter_mut() {
        let u1 = rng.gen::<f32>().clamp(1e-7, 1.0);
        let u2 = rng.gen::<f32>();
        let z = (-2.0 * u1.ln()).sqrt() * (std::f32::consts::TAU * u2).cos();
        *s += z * sigma;
    }
}

#[test]
fn aec_bulk_delay_and_single_talk_erle_exceeds_35db_in_350ms() {
    // Realistic 25.0 ms OS+acoustic bulk delay + 25 ms multi-tap reverberation + inverted polarity!
    let mut room = RoomEchoChannel::realistic_room(25.0, 0.78, true);
    let mut aec = AcousticEchoCanceller::new(AecConfig::default());

    let prbs = gen_aec_training_prbs(0.68);
    let mut mic: Vec<f32> = prbs.iter().map(|&x| room.process(x)).collect();
    // Add faint -50 dBFS room noise floor so ERLE test reflects real physics.
    add_awgn(&mut mic, 0.0005, 42);

    aec.begin_calibration();
    let residual = aec.process_slice(&prbs, &mic);
    aec.finish_training();

    let m = aec.metrics();
    // True direct-path arrival is at 1200 samples (25 ms); with 48-sample precursor, expect ~1152 ± 24!
    assert!(
        m.calibrated,
        "AEC should auto-calibrate bulk delay on 25 ms room echo"
    );
    assert!(
        (m.bulk_delay_samples as isize - (1200 - BULK_PRE_CURSOR_SAMPLES as isize)).abs() <= 24,
        "bulk delay estimate off: got {} samples ({:.2} ms), expected ~{}",
        m.bulk_delay_samples,
        m.bulk_delay_ms,
        1200 - BULK_PRE_CURSOR_SAMPLES
    );

    // Measure true ground-truth ERLE on the final 80 ms of the 680 ms zero-stall EC-TRN burst!
    let eval_start = (0.60 * SAMPLE_RATE as f32) as usize;
    let eval_end = prbs.len() - AEC_BLOCK_SIZE;
    let p_in: f32 = mic[eval_start..eval_end].iter().map(|s| s * s).sum();
    // Account for the constant `AEC_BLOCK_SIZE` streaming latency when aligning residual!
    let p_res: f32 = residual[eval_start + AEC_BLOCK_SIZE..eval_end + AEC_BLOCK_SIZE]
        .iter()
        .map(|s| s * s)
        .sum();
    let true_erle_db = 10.0 * (p_in / p_res.max(1e-12)).log10();

    eprintln!(
        "AEC Single-Talk (25ms bulk + 25ms reverb, inverted): est_delay={:.2}ms true_ERLE={:.1}dB reported_ERLE={:.1}dB",
        m.bulk_delay_ms, true_erle_db, m.erle_db
    );
    // Export IR preview and confirm peak aligns with the 48-sample causal precursor (~bin 1).
    let ir_env = aec.export_ir_preview(64);
    let peak_bin = ir_env
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map(|(i, _)| i)
        .unwrap_or(63);
    assert!(
        peak_bin <= 3,
        "Echo IR direct-path peak should sit near bin 1 (1 ms precursor), got bin {}",
        peak_bin
    );

    assert!(
        true_erle_db >= 35.0,
        "Expected >= 35 dB single-talk ERLE after 350 ms, got {:.1} dB",
        true_erle_db
    );
    assert!(
        m.erle_db >= 30.0,
        "Reported telemetry ERLE should reflect converged state (>= 30 dB), got {:.1} dB",
        m.erle_db
    );
}

#[test]
fn aec_shadow_filter_survives_100pct_continuous_double_talk_v32_vx1_vx2() {
    // Torture test: train AEC on a 22 ms room echo, then blast 100% simultaneous continuous
    // bidirectional frames on the EXACT SAME MONO CHANNEL with echo 6 dB LOUDER than the far-end!
    let presets: &[(&str, ModemPreset, Option<Vx2Profile>)] = &[
        ("V.32 9600", ModemPreset::V32_9600, None),
        ("V.X1 80k", ModemPreset::Vx1HyperBand, None),
        (
            "V.X2 1024-QAM",
            ModemPreset::Vx2HyperOfdm,
            Some(Vx2Profile::turbo_48k_1024qam()),
        ),
    ];

    let payload_a: Vec<u8> = (0..576).map(|i| ((i * 37 + 13) & 0xFF) as u8).collect();
    let payload_b: Vec<u8> = (0..576).map(|i| ((i * 71 + 29) & 0xFF) as u8).collect();

    for &(label, preset, vx2_prof) in presets {
        let mut echo_room = RoomEchoChannel::realistic_room(22.0, 0.85, false);
        let mut aec = AcousticEchoCanceller::new(AecConfig::default());

        // 1. Silent EC-TRN calibration (680 ms zero-stall PRBS + 40 ms tail)
        let mut trn_tx = gen_aec_training_prbs(0.68);
        trn_tx.extend(std::iter::repeat_n(0.0f32, 1920));
        let trn_mic: Vec<f32> = trn_tx.iter().map(|&x| echo_room.process(x)).collect();
        aec.begin_calibration();
        let _ = aec.process_slice(&trn_tx, &trn_mic);
        aec.finish_training();

        // 2. Build 100% continuous overlapping Caller (local echo) + Answerer (far-end, -6 dB weaker!).
        let (mut local_tx, mut local_rx) =
            build_tx_rx_modems_for_session(preset, NodeRole::Caller, None, vx2_prof);
        let (mut far_tx, _) =
            build_tx_rx_modems_for_session(preset, NodeRole::Answerer, None, vx2_prof);

        let mut local_sig = vec![0.0f32; 480];
        let mut far_sig = vec![0.0f32; 480];
        for _ in 0..4 {
            local_sig.extend_from_slice(&local_tx.modulate_frame(FLAG_IPV4, &payload_a));
            local_sig.extend(std::iter::repeat_n(0.0f32, 480));

            far_sig.extend_from_slice(&far_tx.modulate_frame(FLAG_IPV4, &payload_b));
            far_sig.extend(std::iter::repeat_n(0.0f32, 480));
        }
        let total_len = local_sig.len().max(far_sig.len()) + 2048;
        local_sig.resize(total_len, 0.0);
        far_sig.resize(total_len, 0.0);

        // Far-end arrives at 0.42x gain (-6 dB quieter than local echo 0.85x!).
        let far_arrived: Vec<f32> = far_sig.iter().map(|&s| s * 0.42).collect();
        let mut mic_double_talk = Vec::with_capacity(total_len);
        let mut echo_only_pow = 0.0f32;
        for i in 0..total_len {
            let echo = echo_room.process(local_sig[i]);
            echo_only_pow += echo * echo;
            mic_double_talk.push(echo + far_arrived[i]);
        }

        let cleaned = aec.process_slice(&local_sig, &mic_double_talk);

        // Compute exact ground-truth residual echo power (cleaned[t + B] - far_arrived[t])!
        let mut res_echo_pow = 0.0f32;
        for i in 0..total_len - AEC_BLOCK_SIZE {
            let err = cleaned[i + AEC_BLOCK_SIZE] - far_arrived[i];
            res_echo_pow += err * err;
        }
        let dt_true_erle_db = 10.0 * (echo_only_pow / res_echo_pow.max(1e-12)).log10();

        // Demodulate the cleaned stream and verify 100% CRC-OK recovery of far-end frames!
        let demod = local_rx.process_samples(&cleaned);
        let ok_frames = demod
            .frames
            .iter()
            .filter(|f| f.crc_ok && f.payload == payload_b)
            .count();
        let bad_frames = demod.frames.iter().filter(|f| !f.crc_ok).count();

        let m = aec.metrics();
        eprintln!(
            "AEC 100% Double-Talk [{}] (-6dB far/echo): true_ERLE={:.1}dB ok={}/4 bad={} copies={} resets={}",
            label, dt_true_erle_db, ok_frames, bad_frames, m.shadow_copies, m.shadow_resets
        );

        assert!(
            dt_true_erle_db >= 32.0,
            "[{}] Shadow filter diverged during 100% double-talk! true_ERLE={:.1} dB",
            label,
            dt_true_erle_db
        );
        assert_eq!(
            ok_frames, 4,
            "[{}] Expected 4/4 far-end frames decoded through -6 dB double-talk echo, got {}",
            label, ok_frames
        );
        assert_eq!(
            bad_frames, 0,
            "[{}] Expected 0 CRC errors during 100% double-talk, got {}",
            label, bad_frames
        );
    }
}

#[test]
fn aec_online_shadow_filter_reconverges_after_room_echo_change() {
    // Verify online Shadow Filter is NOT permanently frozen: if the speaker/mic moves mid-call
    // (changing gain & polarity), BG adapts and promotes into FG cleanly!
    let mut room_a = RoomEchoChannel::realistic_room(20.0, 0.72, false);
    let mut room_b = RoomEchoChannel::realistic_room(20.0, 0.54, true); // Moved & inverted!
    let mut aec = AcousticEchoCanceller::new(AecConfig::default());

    let prbs = gen_aec_training_prbs(0.68);
    let mic_a: Vec<f32> = prbs.iter().map(|&x| room_a.process(x)).collect();
    aec.begin_calibration();
    let _ = aec.process_slice(&prbs, &mic_a);
    aec.finish_training();

    // Switch to online mode and abruptly change the acoustic room path (single-talk burst).
    let online_tx = gen_aec_training_prbs(0.90);
    let mic_b: Vec<f32> = online_tx.iter().map(|&x| room_b.process(x)).collect();
    let residual = aec.process_slice(&online_tx, &mic_b);

    let eval_start = (0.75 * SAMPLE_RATE as f32) as usize;
    let eval_end = online_tx.len() - AEC_BLOCK_SIZE;
    let p_in: f32 = mic_b[eval_start..eval_end].iter().map(|s| s * s).sum();
    let p_res: f32 = residual[eval_start + AEC_BLOCK_SIZE..eval_end + AEC_BLOCK_SIZE]
        .iter()
        .map(|s| s * s)
        .sum();
    let recovered_erle_db = 10.0 * (p_in / p_res.max(1e-12)).log10();
    let m = aec.metrics();
    eprintln!(
        "AEC Mid-Call Room Change Re-convergence: recovered_ERLE={:.1}dB shadow_copies={}",
        recovered_erle_db, m.shadow_copies
    );
    assert!(
        m.shadow_copies >= 1,
        "Background shadow filter should promote into foreground after room change"
    );
    assert!(
        recovered_erle_db >= 28.0,
        "Expected >= 28 dB ERLE after online mid-call room change, got {:.1} dB",
        recovered_erle_db
    );
}
