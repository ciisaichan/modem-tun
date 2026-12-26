//! Unit and channel impairment tests for `V.X2 HyperOFDM v2.0`.

use super::*;
use std::f32::consts::TAU;
use crate::audio::coreaudio::StreamingResampler;
use crate::audio::SoftAgc;
use crate::config::LdpcRate;
use crate::dsp::framing::FLAG_IPV4;
use crate::dsp::modem::{ModemDemodulator, ModemModulator};
use crate::dsp::rrc::PstnLineFilter;
use crate::dsp::SAMPLE_RATE;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

fn add_awgn(signal: &[f32], snr_db: f32, seed: u64) -> Vec<f32> {
    let mut rng = StdRng::seed_from_u64(seed);
    let active: Vec<f32> = signal.iter().copied().filter(|s| s.abs() > 1e-4).collect();
    let sig_pwr = active.iter().map(|&s| s * s).sum::<f32>() / active.len().max(1) as f32;
    let noise_sigma = (sig_pwr / 10.0f32.powf(snr_db / 10.0)).sqrt();
    signal
        .iter()
        .map(|&s| {
            let u1 = rng.gen::<f32>().clamp(1e-7, 1.0);
            let u2 = rng.gen::<f32>();
            let n = (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos() * noise_sigma;
            s + n
        })
        .collect()
}

#[test]
fn vx2_ofdm_1024qam_256qam_64qam_16qam_qpsk_roundtrip_and_throughput() {
    let profiles = [
        ("Turbo-48k-1024QAM", Vx2Profile::turbo_48k_1024qam(), 55.0f32),
        ("Clean-44k-1024QAM", Vx2Profile::clean_44k_1024qam(), 36.0f32),
        (
            "HiFi-256QAM",
            Vx2Profile {
                subband_bits: [8, 8, 8, 8, 8, 8, 8, 0],
                ldpc_rate: LdpcRate::Rate7_8,
                cp_len: 32,
            },
            30.0f32,
        ),
        (
            "Wide-64QAM",
            Vx2Profile {
                subband_bits: [6, 6, 6, 6, 6, 6, 6, 0],
                ldpc_rate: LdpcRate::Rate5_6,
                cp_len: 32,
            },
            23.0f32,
        ),
        (
            "Acoustic-Mixed",
            Vx2Profile {
                subband_bits: [8, 8, 6, 6, 4, 4, 2, 0],
                ldpc_rate: LdpcRate::Rate3_4,
                cp_len: 64,
            },
            24.0f32,
        ),
        (
            "Robust-QPSK",
            Vx2Profile::robust_control(true),
            9.5f32,
        ),
    ];

    // Verify peak 48 kHz profile achieves > 165 kbps net / > 190 kbps raw mono!
    let turbo = Vx2Profile::turbo_48k_1024qam();
    assert!(
        turbo.net_bitrate_bps() >= 165_000,
        "Expected >=165k net, got {}",
        turbo.net_bitrate_bps()
    );
    assert!(
        turbo.raw_bitrate_bps() >= 190_000,
        "Expected >=190k raw, got {}",
        turbo.raw_bitrate_bps()
    );

    let payload_576: Vec<u8> = (0..576).map(|i| ((i * 73 + 17) & 0xFF) as u8).collect();
    let payload_1500: Vec<u8> = (0..1500).map(|i| ((i * 41 + 93) & 0xFF) as u8).collect();

    for (idx, (name, profile, snr_db)) in profiles.iter().enumerate() {
        let mut tx = OfdmModulator::new(*profile);
        let mut rx = OfdmDemodulator::new(*profile);

        let mut wire = vec![0.0f32; 317]; // Arbitrary non-aligned offset
        wire.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload_576));
        wire.extend(std::iter::repeat_n(0.0f32, 240));
        wire.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload_1500));
        wire.extend(std::iter::repeat_n(0.0f32, 2400));

        let noisy = if *snr_db >= 50.0 {
            wire
        } else {
            add_awgn(&wire, *snr_db, 0x5658_0200 + idx as u64)
        };

        // Feed in realistic 256-sample streaming chunks!
        let mut decoded = Vec::new();
        let mut evm_sum = 0.0f32;
        let mut evm_cnt = 0usize;
        for ch in noisy.chunks(256) {
            let out = rx.process_samples(ch);
            for pt in &out.constellation_points {
                evm_sum += pt.evm;
                evm_cnt += 1;
            }
            decoded.extend(out.frames);
        }

        assert_eq!(
            decoded.len(),
            2,
            "V.X2 {} expected 2 frames at {:.1} dB SNR, got {}",
            name,
            snr_db,
            decoded.len()
        );
        assert!(
            decoded[0].crc_ok && decoded[0].payload == payload_576,
            "V.X2 {} 576B frame failed at {:.1} dB SNR (avg EVM={:.1}%)",
            name,
            snr_db,
            (evm_sum / evm_cnt.max(1) as f32) * 100.0
        );
        assert!(
            decoded[1].crc_ok && decoded[1].payload == payload_1500,
            "V.X2 {} 1500B frame failed at {:.1} dB SNR (avg EVM={:.1}%)",
            name,
            snr_db,
            (evm_sum / evm_cnt.max(1) as f32) * 100.0
        );
    }
}

#[test]
fn vx2_ofdm_survives_100ppm_clock_drift_and_20x_576b_burst() {
    let profile = Vx2Profile::turbo_48k_1024qam();
    let mut tx = OfdmModulator::new(profile);
    let mut rx = OfdmDemodulator::new(profile);

    let mut expected = Vec::new();
    let mut clean = vec![0.0f32; 257];
    for i in 0..10u8 {
        let p: Vec<u8> = (0..576)
            .map(|j| ((j * 53 + i as usize * 19 + 7) & 0xFF) as u8)
            .collect();
        clean.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &p));
        clean.extend(std::iter::repeat_n(0.0f32, 320));
        expected.push(p);
    }
    clean.extend(std::iter::repeat_n(0.0f32, 2400));

    // Resample by +100 ppm (simulating two mismatched PC crystal oscillators!) using high-fidelity sinc.
    let mut drift_rs = StreamingResampler::new(48_000, 48_005); // +104 ppm!
    let mut drifted = Vec::with_capacity(clean.len() + 64);
    for &s in &clean {
        drift_rs.push_src(s, |v| drifted.push(v));
    }
    drifted.extend(std::iter::repeat_n(0.0f32, 2400));

    let mut got = Vec::new();
    for ch in drifted.chunks(256) {
        got.extend(rx.process_samples(ch).frames);
    }
    assert_eq!(got.len(), expected.len(), "100 ppm drift dropped frames");
    for (i, (f, exp)) in got.iter().zip(expected.iter()).enumerate() {
        assert!(
            f.crc_ok && f.payload == *exp,
            "100 ppm 1024-QAM frame #{} failed CRC!",
            i
        );
    }
}

#[test]
fn vx2_ofdm_survives_44100hz_resampling_pstn_and_soft_agc() {
    // 1. 44.1 kHz hardware resampling at 152 kbps net 1024-QAM!
    let prof_44k = Vx2Profile::clean_44k_1024qam();
    let mut tx = OfdmModulator::new(prof_44k);
    let mut rx = OfdmDemodulator::new(prof_44k);
    let payload: Vec<u8> = (0..1500).map(|i| ((i * 61 + 29) & 0xFF) as u8).collect();
    let mut src = vec![0.0f32; 200];
    src.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload));
    src.extend(std::iter::repeat_n(0.0f32, 2400));

    let mut to_44 = StreamingResampler::new(48_000, 44_100);
    let mut from_44 = StreamingResampler::new(44_100, 48_000);
    let mut hw = Vec::new();
    for &s in &src {
        to_44.push_src(s, |v| hw.push(v));
    }
    let mut back = Vec::new();
    for &s in &hw {
        from_44.push_src(s, |v| back.push(v));
    }
    back.extend(std::iter::repeat_n(0.0f32, 2400));

    let out = rx.process_samples(&back);
    assert_eq!(out.frames.len(), 1, "44.1 kHz 1024-QAM missed frame");
    assert!(
        out.frames[0].crc_ok && out.frames[0].payload == payload,
        "44.1 kHz 1024-QAM failed CRC!"
    );

    // 2. Sounder accurately detects 48 kHz clean (1024-QAM x8), 31 dB noisy (256-QAM),
    //    and 300-3400 Hz PSTN filter (SB0 only)!
    let sounder = gen_vx2_sounder();
    let clean_probe = analyze_vx2_sounder(&sounder).expect("clean sounder");
    assert_eq!(
        clean_probe.recommended_profile(),
        Vx2Profile::turbo_48k_1024qam(),
        "Clean 48 kHz probe did not pick Turbo 1024-QAM x8: {:?}",
        clean_probe
    );

    let noisy31 = add_awgn(&sounder, 31.0, 0x3131);
    let probe31 = analyze_vx2_sounder(&noisy31).expect("31 dB sounder");
    let rec31 = probe31.recommended_profile();
    assert_eq!(
        rec31.dominant_bits_per_sc(),
        8,
        "31 dB probe should pick 256-QAM (8 b/sc), got {:?} from {:?}",
        rec31,
        probe31
    );

    let mut pstn = PstnLineFilter::new(SAMPLE_RATE);
    let pstn_snd: Vec<f32> = sounder.iter().map(|&s| pstn.process(s)).collect();
    let probe_pstn = analyze_vx2_sounder(&pstn_snd).expect("PSTN sounder");
    let rec_pstn = probe_pstn.recommended_profile();
    assert!(
        rec_pstn.subband_bits[0] >= 6 && rec_pstn.subband_bits[2..].iter().all(|&b| b == 0),
        "PSTN probe should activate only voiceband SB0, got {:?} from {:?}",
        rec_pstn,
        probe_pstn
    );

    // Verify actual PSTN data frame decodes cleanly under the negotiated PSTN profile!
    let mut tx_p = OfdmModulator::new(rec_pstn);
    let mut rx_p = OfdmDemodulator::new(rec_pstn);
    let mut pstn2 = PstnLineFilter::new(SAMPLE_RATE);
    let mut raw_p = vec![0.0f32; 256];
    raw_p.extend_from_slice(&tx_p.modulate_frame(FLAG_IPV4, &payload[..576]));
    raw_p.extend(std::iter::repeat_n(0.0f32, 2400));
    let filt_p: Vec<f32> = raw_p.iter().map(|&s| pstn2.process(s)).collect();
    let out_p = rx_p.process_samples(&filt_p);
    assert_eq!(out_p.frames.len(), 1);
    assert!(out_p.frames[0].crc_ok && out_p.frames[0].payload == payload[..576]);

    // 3. SoftAgc ON across 0.05x .. 1.80x produces 0 hard clipping & 100% CRC OK on 1024-QAM!
    for &scale in &[1.0f32, 0.20, 0.05, 1.80] {
        let mut tx_a = OfdmModulator::new(Vx2Profile::turbo_48k_1024qam());
        let mut rx_a = OfdmDemodulator::new(Vx2Profile::turbo_48k_1024qam());
        let mut agc = SoftAgc::default();
        let mut stream = vec![0.0f32; 12_000];
        for _ in 0..3 {
            let f = tx_a.modulate_frame(FLAG_IPV4, &payload[..576]);
            stream.extend(f.iter().map(|&s| s * scale));
            stream.extend(std::iter::repeat_n(0.0f32, 12_000));
        }
        let mut clipped = 0usize;
        let processed: Vec<f32> = stream
            .iter()
            .map(|&s| {
                let (y, _) = agc.process(s, 1.0, true);
                if y.abs() >= 0.979 {
                    clipped += 1;
                }
                y
            })
            .collect();
        assert_eq!(clipped, 0, "SoftAgc clipped on V.X2 at scale {}", scale);
        let res = rx_a.process_samples(&processed);
        assert_eq!(
            res.frames.iter().filter(|f| f.crc_ok).count(),
            3,
            "SoftAgc + V.X2 1024-QAM failed at scale {}",
            scale
        );
    }
}

#[test]
fn fast_lut_gray_pam_demapper_matches_exhaustive_max_log_llr() {
    for &bits_per_sc in &[2u8, 4, 6, 8, 10] {
        let m = (bits_per_sc / 2) as usize;
        let (m_axis, norm) = qam_axis_norm(bits_per_sc);
        let var_1d = 0.0025f32;
        for step in -200..=200 {
            let y = step as f32 * 0.0117;
            // Brute-force reference
            let mut min_d0 = [f32::MAX; 5];
            let mut min_d1 = [f32::MAX; 5];
            let mut best_dist = f32::MAX;
            let mut best_coord = 0.0f32;
            let mut best_idx = 0usize;
            for idx in 0..m_axis {
                let coord = (2 * idx as i32 - (m_axis as i32 - 1)) as f32 * norm;
                let d2 = (y - coord) * (y - coord);
                if d2 < best_dist {
                    best_dist = d2;
                    best_coord = coord;
                    best_idx = idx;
                }
                let g = bin_to_gray(idx);
                for bp in 0..m {
                    if ((g >> (m - 1 - bp)) & 1) == 0 {
                        min_d0[bp] = min_d0[bp].min(d2);
                    } else {
                        min_d1[bp] = min_d1[bp].min(d2);
                    }
                }
            }
            let inv_2var = 1.0 / (2.0 * var_1d);
            let mut ref_llrs = Vec::with_capacity(m);
            for bp in 0..m {
                ref_llrs.push(((min_d1[bp] - min_d0[bp]) * inv_2var).clamp(-40.0, 40.0));
            }

            let mut fast_llrs = Vec::with_capacity(m);
            let (fc, fi) = demap_gray_pam_axis(y, m, m_axis, norm, var_1d, &mut fast_llrs);
            assert!(
                ((y - fc).abs() - (y - best_coord).abs()).abs() < 1e-5,
                "m={} y={} nearest distance mismatch (fi={} best_idx={})",
                m,
                y,
                fi,
                best_idx
            );
            if ((y - fc).abs() - (y - best_coord).abs()).abs() < 1e-6 && (fc - best_coord).abs() < 1e-6 {
                assert_eq!(fi, best_idx, "m={} y={} idx mismatch", m, y);
            }
            for bp in 0..m {
                assert!(
                    (fast_llrs[bp] - ref_llrs[bp]).abs() < 1e-4,
                    "m={} y={} bp={} fast={} ref={}",
                    m,
                    y,
                    bp,
                    fast_llrs[bp],
                    ref_llrs[bp]
                );
            }
        }
    }
}
