//! Unit and burst stress tests for ITU-T V.22/V.22bis/V.29/V.32 and V.X1 HyperBand QAM.

use super::*;
use crate::config::{ModemPreset, Vx1Tier};
use crate::dsp::framing::FLAG_IPV4;
use crate::dsp::modem::{ModemDemodulator, ModemModulator};
use crate::dsp::rrc::PstnLineFilter;
use crate::dsp::SAMPLE_RATE;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

fn add_awgn(samples: &mut [f32], snr_db: f32, seed: u64) {
    let sig_pow: f32 = samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32;
    let sigma = (sig_pow / 10.0f32.powf(snr_db / 10.0)).sqrt();
    let mut rng = StdRng::seed_from_u64(seed);
    for s in samples.iter_mut() {
        let u1 = rng.gen::<f32>().clamp(1e-7, 1.0);
        let u2 = rng.gen::<f32>();
        let z = (-2.0 * u1.ln()).sqrt() * (std::f32::consts::TAU * u2).cos();
        *s += z * sigma;
    }
}

#[test]
fn all_qam_dpsk_standards_roundtrip_arbitrary_offset_and_phase() {
    let payload: Vec<u8> = (0u8..96).collect();
    let presets = [
        ModemPreset::V22,
        ModemPreset::V22bis,
        ModemPreset::V32_4800,
        ModemPreset::V29_9600,
        ModemPreset::V32_9600,
    ];

    for preset in presets {
        for &init_phase_deg in &[0.0f64, 37.0, 143.0, 261.0] {
            let profile = QamProfile::for_standard(preset, false);
            let mut tx = QamModulator::new(profile.clone());
            tx.carrier_phase = init_phase_deg.to_radians();
            let mut rx = QamDemodulator::new(profile);

            let mut audio = vec![0.0f32; 47];
            audio.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload));
            audio.extend(std::iter::repeat_n(0.0f32, 600));

            let mut decoded = Vec::new();
            let mut pts = Vec::new();
            for chunk in audio.chunks(256) {
                let out = rx.process_samples(chunk);
                decoded.extend(out.frames);
                pts.extend(out.constellation_points);
            }

            assert_eq!(
                decoded.len(),
                1,
                "{:?} phase={}deg failed to lock",
                preset,
                init_phase_deg
            );
            assert!(decoded[0].crc_ok, "{:?} CRC failed", preset);
            assert_eq!(decoded[0].payload, payload);
            let avg_evm = pts.iter().map(|p| p.evm).sum::<f32>() / pts.len().max(1) as f32;
            assert!(
                avg_evm < 0.12,
                "{:?} clean EVM too high: {:.4}",
                preset,
                avg_evm
            );
        }
    }
}

#[test]
fn v22_and_v22bis_simultaneous_mono_fdd_separation() {
    for preset in [ModemPreset::V22, ModemPreset::V22bis] {
        let payload_a = b"V.22bis 1200 Hz Originate 16-QAM payload!!".to_vec();
        let payload_b = b"V.22bis 2400 Hz Answerer 16-QAM response!!".to_vec();

        let mut tx_a = QamModulator::new(QamProfile::for_standard(preset, false));
        let mut rx_b = QamDemodulator::new(QamProfile::for_standard(preset, false));
        let mut tx_b = QamModulator::new(QamProfile::for_standard(preset, true));
        let mut rx_a = QamDemodulator::new(QamProfile::for_standard(preset, true));

        let sig_a = tx_a.modulate_frame(FLAG_IPV4, &payload_a);
        let sig_b = tx_b.modulate_frame(FLAG_IPV4, &payload_b);

        let len = sig_a.len().max(sig_b.len()) + 900;
        let mut mono = vec![0.0f32; len];
        for i in 0..sig_a.len() {
            mono[55 + i] += sig_a[i] * 0.5;
        }
        for i in 0..sig_b.len() {
            mono[89 + i] += sig_b[i] * 0.5;
        }
        add_awgn(&mut mono, 24.0, 22);

        let out_a = rx_a.process_samples(&mono);
        let out_b = rx_b.process_samples(&mono);
        assert_eq!(out_a.frames.len(), 1, "{:?} A rx failed", preset);
        assert!(out_a.frames[0].crc_ok);
        assert_eq!(out_a.frames[0].payload, payload_b);
        assert_eq!(out_b.frames.len(), 1, "{:?} B rx failed", preset);
        assert!(out_b.frames[0].crc_ok);
        assert_eq!(out_b.frames[0].payload, payload_a);
    }
}

#[test]
fn v29_and_v32_9600_pstn_line_and_100ppm_drift() {
    let payload: Vec<u8> = (0..576).map(|i| (i * 41) as u8).collect();
    for preset in [ModemPreset::V29_9600, ModemPreset::V32_9600] {
        let profile = QamProfile::for_standard(preset, false);
        let mut tx = QamModulator::new(profile.clone());
        let raw = tx.modulate_frame(FLAG_IPV4, &payload);

        // Isolate which impairment contributes to EVM:
        for (tag, use_pstn, ratio, snr) in [
            ("clean", false, 1.0_f64, 99.0_f32),
            ("pstn_only", true, 1.0_f64, 99.0_f32),
            ("drift_only", false, 1.0001_f64, 99.0_f32),
            ("pstn+drift+24dB", true, 1.0001_f64, 24.0_f32),
        ] {
            let mut rx = QamDemodulator::new(profile.clone());
            let mut pstn = PstnLineFilter::new(SAMPLE_RATE);
            let drifted_len = ((raw.len() as f64) / ratio) as usize;
            let mut sig = vec![0.0f32; 41];
            for i in 0..drifted_len {
                let src = i as f64 * ratio;
                let idx = src as usize;
                let frac = (src - idx as f64) as f32;
                let s0 = raw[idx.min(raw.len() - 1)];
                let s1 = raw[(idx + 1).min(raw.len() - 1)];
                let v = s0 + (s1 - s0) * frac;
                sig.push(if use_pstn { pstn.process(v) } else { v });
            }
            sig.extend(std::iter::repeat_n(0.0f32, 400));
            if snr < 50.0 {
                add_awgn(&mut sig, snr, 9600);
            }
            let out = rx.process_samples(&sig);
            let pts = &out.constellation_points;
            let avg = pts.iter().map(|p| p.evm).sum::<f32>() / pts.len().max(1) as f32;
            let ok = out.frames.first().map(|f| f.crc_ok).unwrap_or(false);
            println!("{:?} [{}]: frames={} crc_ok={} avg_evm={:.4}", preset, tag, out.frames.len(), ok, avg);
            if tag == "pstn+drift+24dB" {
                assert_eq!(out.frames.len(), 1, "{:?} drifted+PSTN failed", preset);
                assert!(ok, "{:?} CRC failed", preset);
                assert_eq!(out.frames[0].payload, payload);
            }
        }
    }
}

#[test]
fn repro_v32_9600_back_to_back_random_576b_http_burst() {
    let profile = QamProfile::for_standard(ModemPreset::V32_9600, false);
    let mut tx = QamModulator::new(profile.clone());
    let mut rx = QamDemodulator::new(profile);
    let mut rng = StdRng::seed_from_u64(0xDEAD_BEEF_1600);

    let mut stream = vec![0.0f32; 128];
    let mut expected = Vec::new();
    let mut max_peak = 0.0f32;
    let mut clipped_frames = 0usize;
    for idx in 0..100 {
        let mut pkt = vec![0u8; 576];
        match idx % 5 {
            0 => pkt.fill(0x00),
            1 => pkt.fill(0xFF),
            2 => {
                for (j, b) in pkt.iter_mut().enumerate() {
                    *b = if j % 2 == 0 { 0x55 } else { 0xAA };
                }
            }
            _ => rng.fill(&mut pkt[..]),
        }
        let pcm = tx.modulate_frame(FLAG_IPV4, &pkt);
        let p = pcm.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        max_peak = max_peak.max(p);
        if p >= 0.979 {
            clipped_frames += 1;
        }
        stream.extend_from_slice(&pcm);
        stream.extend(std::iter::repeat_n(0.0f32, 480));
        expected.push(pkt);
    }
    stream.extend(std::iter::repeat_n(0.0f32, 1000));

    let mut received = Vec::new();
    let mut crc_bad = 0usize;
    let mut frame_idx = 0usize;
    for chunk in stream.chunks(256) {
        let out = rx.process_samples(chunk);
        for f in out.frames {
            if !f.crc_ok {
                crc_bad += 1;
                if crc_bad <= 5 {
                    let first_diff = f
                        .payload
                        .iter()
                        .zip(expected[frame_idx].iter())
                        .position(|(a, b)| a != b);
                    println!(
                        "  BAD frame #{}: pattern={} first_diff_byte={:?}",
                        frame_idx,
                        frame_idx % 5,
                        first_diff
                    );
                }
            }
            received.push(f);
            frame_idx += 1;
        }
    }
    println!(
        "V32_9600 100x576B burst: max_peak={:.4} clipped={}/100 received={}/100 crc_bad={}",
        max_peak,
        clipped_frames,
        received.len(),
        crc_bad
    );
    assert_eq!(received.len(), expected.len(), "missed frames");
    assert_eq!(crc_bad, 0, "CRC errors on clean back-to-back V32 9600 frames");
}

#[test]
fn vx1_cross32_all_tiers_and_100x576b_burst() {
    let payload = b"V.X1 HyperBand v1.0 wideband 32-Cross QAM payload verification!".to_vec();
    for tier in Vx1Tier::ALL {
        let prof = QamProfile::for_vx1_tier(tier);
        let mut tx = QamModulator::new(prof.clone());
        let mut rx = QamDemodulator::new(prof);
        tx.carrier_phase = 1.73;

        let raw = tx.modulate_frame(FLAG_IPV4, &payload);
        // Apply 100 ppm clock drift + fractional timing offset.
        let ratio = 1.0 + 100e-6;
        let drifted_len = ((raw.len() - 1) as f64 / ratio) as usize;
        let mut sig = vec![0.0f32; 37];
        for i in 0..drifted_len {
            let src = i as f64 * ratio;
            let idx = src as usize;
            let frac = (src - idx as f64) as f32;
            let s0 = raw[idx.min(raw.len() - 1)];
            let s1 = raw[(idx + 1).min(raw.len() - 1)];
            sig.push(s0 + (s1 - s0) * frac);
        }
        sig.extend(std::iter::repeat_n(0.0f32, 320));
        add_awgn(&mut sig, 28.0, 0x7100 + tier.bitrate_bps() as u64);

        let out = rx.process_samples(&sig);
        let avg_evm = out.constellation_points.iter().map(|p| p.evm).sum::<f32>()
            / out.constellation_points.len().max(1) as f32;
        println!(
            "VX1 {} ({} bps): frames={} crc_ok={} avg_evm={:.4}",
            tier.code(),
            tier.bitrate_bps(),
            out.frames.len(),
            out.frames.first().map(|f| f.crc_ok).unwrap_or(false),
            avg_evm
        );
        assert_eq!(out.frames.len(), 1, "{:?} failed to lock", tier);
        assert!(out.frames[0].crc_ok, "{:?} CRC failed", tier);
        assert_eq!(out.frames[0].payload, payload);
    }

    // Back-to-back 100 x 576 B stress burst at full 80,000 bps (VX1-T4 16 kBd 32-Cross QAM).
    let prof = QamProfile::for_vx1_tier(Vx1Tier::T4Turbo80k);
    let mut tx = QamModulator::new(prof.clone());
    let mut rx = QamDemodulator::new(prof);
    let mut rng = StdRng::seed_from_u64(0xBEEF_3280);

    let mut stream = vec![0.0f32; 96];
    let mut expected = Vec::new();
    for idx in 0..100 {
        let mut pkt = vec![0u8; 576];
        match idx % 4 {
            0 => pkt.fill(0x00),
            1 => pkt.fill(0xFF),
            2 => {
                for (j, b) in pkt.iter_mut().enumerate() {
                    *b = if j % 2 == 0 { 0x55 } else { 0xAA };
                }
            }
            _ => rng.fill(&mut pkt[..]),
        }
        let pcm = tx.modulate_frame(FLAG_IPV4, &pkt);
        stream.extend_from_slice(&pcm);
        stream.extend(std::iter::repeat_n(0.0f32, 240));
        expected.push(pkt);
    }
    stream.extend(std::iter::repeat_n(0.0f32, 600));

    let mut received = 0usize;
    let mut crc_bad = 0usize;
    let mut evm_sum = 0.0f32;
    let mut evm_cnt = 0usize;
    for chunk in stream.chunks(256) {
        let out = rx.process_samples(chunk);
        for p in &out.constellation_points {
            evm_sum += p.evm;
            evm_cnt += 1;
        }
        for f in out.frames {
            if !f.crc_ok || f.payload != expected[received] {
                crc_bad += 1;
            }
            received += 1;
        }
    }
    let avg_evm = evm_sum / evm_cnt.max(1) as f32;
    println!(
        "VX1-T4 80kbps 100x576B burst: received={}/100 crc_bad={} avg_evm={:.4}",
        received, crc_bad, avg_evm
    );
    assert_eq!(received, 100, "missed VX1-T4 frames");
    assert_eq!(crc_bad, 0, "CRC errors on 80kbps 32-Cross QAM burst");
    assert!(avg_evm < 0.06, "clean 32-QAM EVM too high: {:.4}", avg_evm);
}

#[test]
fn vx1_80k_survives_44100hz_resampling_and_20khz_brickwall() {
    use crate::dsp::rrc::design_lowpass_fir;

    let prof = QamProfile::for_vx1_tier(Vx1Tier::T4Turbo80k);
    let mut tx = QamModulator::new(prof.clone());
    let mut rx = QamDemodulator::new(prof);

    let mut rng = StdRng::seed_from_u64(0x44100);
    let mut payload = vec![0u8; 576];
    rng.fill(&mut payload[..]);

    let mut tx_48k = vec![0.0f32; 128];
    tx_48k.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload));
    tx_48k.extend(std::iter::repeat_n(0.0f32, 480));

    // Model a real 44,100 Hz PC audio interface: 20.1 kHz anti-aliasing LPF -> 44.1 kHz -> 48 kHz.
    let aa_lpf = design_lowpass_fir(20_100.0, 48_000.0, 129);
    let mut filtered = vec![0.0f32; tx_48k.len()];
    let half = aa_lpf.len() / 2;
    for i in 0..tx_48k.len() {
        let mut acc = 0.0f32;
        for (k, &h) in aa_lpf.iter().enumerate() {
            let idx = i as isize + k as isize - half as isize;
            if idx >= 0 && (idx as usize) < tx_48k.len() {
                acc += tx_48k[idx as usize] * h;
            }
        }
        filtered[i] = acc;
    }

    // Windowed-sinc (16-tap Lanczos) resample 48,000 Hz -> 44,100 Hz -> 48,000 Hz.
    fn lanczos_resample(input: &[f32], src_sr: f64, dst_sr: f64) -> Vec<f32> {
        let out_len = ((input.len() as f64) * dst_sr / src_sr).floor() as usize;
        let mut out = Vec::with_capacity(out_len);
        let a = 8isize;
        for i in 0..out_len {
            let pos = (i as f64) * src_sr / dst_sr;
            let center = pos.floor() as isize;
            let mut sum = 0.0f64;
            let mut wsum = 0.0f64;
            for k in (center - a + 1)..=(center + a) {
                if k < 0 || (k as usize) >= input.len() {
                    continue;
                }
                let d = pos - k as f64;
                let w = if d.abs() < 1e-9 {
                    1.0
                } else if d.abs() < a as f64 {
                    let px = std::f64::consts::PI * d;
                    (px.sin() / px) * ((px / a as f64).sin() / (px / a as f64))
                } else {
                    0.0
                };
                sum += input[k as usize] as f64 * w;
                wsum += w;
            }
            out.push((sum / wsum.max(1e-12)) as f32);
        }
        out
    }

    let pcm_44100 = lanczos_resample(&filtered, 48_000.0, 44_100.0);
    let mut back_48k = lanczos_resample(&pcm_44100, 44_100.0, 48_000.0);
    back_48k.extend(std::iter::repeat_n(0.0f32, 320));

    let out = rx.process_samples(&back_48k);
    let avg_evm = out.constellation_points.iter().map(|p| p.evm).sum::<f32>()
        / out.constellation_points.len().max(1) as f32;
    println!(
        "VX1-T4 80kbps via 44.1kHz resampling + 20.1kHz LPF: frames={} crc_ok={} avg_evm={:.4}",
        out.frames.len(),
        out.frames.first().map(|f| f.crc_ok).unwrap_or(false),
        avg_evm
    );
    assert_eq!(out.frames.len(), 1, "failed to lock after 44.1kHz roundtrip");
    assert!(out.frames[0].crc_ok, "CRC failed after 44.1kHz roundtrip");
    assert_eq!(out.frames[0].payload, payload);
}

#[test]
fn vx1_t4_and_t3_survive_analog_headphone_recorder_multipath_and_sco() {
    // Measured physical impulse response of real External Headphones -> TASCAM DR Series
    // (resonant transducer/anti-aliasing dispersion -2..+8 + post-cursor echoes out to +63 samples).
    let ir_taps: &[(usize, f32)] = &[
        (0, 0.16),
        (1, 0.58),
        (2, 1.00),
        (3, 0.56),
        (4, -0.41),
        (5, -0.39),
        (6, 0.25),
        (7, 0.28),
        (10, 0.06),
        (35, -0.08),
        (36, -0.06),
        (43, -0.06),
        (48, -0.08),
        (49, -0.07),
        (52, -0.06),
        (53, -0.07),
        (64, -0.07),
        (65, -0.06),
    ];
    let ir_len = 66usize;
    let mut h = vec![0.0f32; ir_len];
    for &(idx, val) in ir_taps {
        h[idx] = val;
    }
    let h_norm = h.iter().map(|v| v * v).sum::<f32>().sqrt();
    for v in &mut h {
        *v /= h_norm;
    }

    let payload: Vec<u8> = (0..576).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
    for tier in [Vx1Tier::T4Turbo80k, Vx1Tier::T3HiFi60k] {
        let prof = QamProfile::for_vx1_tier(tier);
        let mut tx = QamModulator::new(prof.clone());
        let mut rx = QamDemodulator::new(prof);
        tx.carrier_phase = 0.85;

        let mut raw = vec![0.0f32; 128];
        raw.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload));
        raw.extend(std::iter::repeat_n(0.0f32, 480));

        // Convolve with measured dispersive hardware IR + apply 60 ppm SCO + 30 dB AWGN.
        let mut conv = vec![0.0f32; raw.len()];
        for i in 0..raw.len() {
            let mut acc = 0.0f32;
            for (k, &hk) in h.iter().enumerate() {
                if i >= k {
                    acc += raw[i - k] * hk;
                }
            }
            conv[i] = acc;
        }
        let ratio = 1.0 + 60e-6;
        let drifted_len = ((conv.len() - 1) as f64 / ratio) as usize;
        let mut sig = Vec::with_capacity(drifted_len);
        for i in 0..drifted_len {
            let src = i as f64 * ratio;
            let idx = src as usize;
            let frac = (src - idx as f64) as f32;
            sig.push(conv[idx] + (conv[idx + 1] - conv[idx]) * frac);
        }
        add_awgn(&mut sig, 30.0, 0xCAFE + tier.bitrate_bps() as u64);

        let out = rx.process_samples(&sig);
        let avg_evm = out.constellation_points.iter().map(|p| p.evm).sum::<f32>()
            / out.constellation_points.len().max(1) as f32;
        let max_evm = out
            .constellation_points
            .iter()
            .map(|p| p.evm)
            .fold(0.0f32, f32::max);
        println!(
            "VX1 {} over measured headphone->TASCAM IR + 60ppm + 30dB: frames={} crc_ok={} avg_evm={:.1}% max_evm={:.1}%",
            tier.code(),
            out.frames.len(),
            out.frames.first().map(|f| f.crc_ok).unwrap_or(false),
            avg_evm * 100.0,
            max_evm * 100.0,
        );
        assert_eq!(out.frames.len(), 1, "{:?} failed to lock on multipath IR", tier);
        assert!(out.frames[0].crc_ok, "{:?} CRC failed on multipath IR", tier);
        assert_eq!(out.frames[0].payload, payload);
        assert!(
            avg_evm < 0.14,
            "{:?} multipath EVM too high: {:.1}%",
            tier,
            avg_evm * 100.0
        );
    }
}
