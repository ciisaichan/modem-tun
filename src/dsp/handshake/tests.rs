//! Unit tests for handshake Goertzel/DTMF detectors and V.34 / V.X1 comb SNR estimators.

use super::signals::gen_dual_tone;
use super::*;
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
fn v34_comb_snr_estimator_accuracy() {
    // Test clean comb -> high SNR (>45 dB).
    let clean = gen_v34_l1_l2_comb(0.16, 0.34);
    let clean_snr = analyze_v34_comb_block(&clean[4800..4800 + 1920])
        .expect("clean V.34 comb should be detected");
    assert!(clean_snr > 45.0, "clean comb SNR too low: {:.1}", clean_snr);

    // Test 24 dB AWGN -> estimated SNR within ±3.5 dB of 24 dB.
    let mut noisy = clean.clone();
    add_awgn(&mut noisy, 24.0, 34);
    let mut readings = Vec::new();
    for start in (1920..noisy.len() - 1920).step_by(1920) {
        if let Some(s) = analyze_v34_comb_block(&noisy[start..start + 1920]) {
            readings.push(s);
        }
    }
    assert!(readings.len() >= 5, "should detect noisy comb blocks");
    let avg = readings.iter().sum::<f32>() / readings.len() as f32;
    assert!(
        (avg - 24.0).abs() < 3.5,
        "expected ~24 dB SNR, measured {:.1} dB",
        avg
    );
}

#[test]
fn goertzel_detectors_ansam_v32_ac_and_dtmf() {
    let mut ansam = gen_ansam(0.5, true, true);
    add_awgn(&mut ansam, 15.0, 2100);
    assert!(block_matches_single_tone(&ansam[960..1920], 2100.0, 0.30));
    assert!(!block_matches_single_tone(&ansam[960..1920], 1200.0, 0.30));

    let mut ac = gen_dual_tone(600.0, 3000.0, 0.3, 0.44);
    add_awgn(&mut ac, 15.0, 32);
    assert!(block_matches_dual_tone(&ac[960..1920], 600.0, 3000.0, 0.16));

    let dtmf = gen_dial_tone_and_dtmf(DIAL_NUMBER);
    // First digit starts after 280 ms dial tone + 60 ms silence = 340 ms (~16320 samples).
    assert!(block_matches_dtmf(&dtmf[17000..17960]));
    // Pure white noise must NOT false-trigger ANSam or DTMF.
    let mut noise = vec![0.2f32; 1920];
    add_awgn(&mut noise, -20.0, 999);
    assert!(!block_matches_single_tone(&noise[..960], 2100.0, 0.30));
    assert!(!block_matches_dtmf(&noise[..960]));
}

#[test]
fn vx1_comb_probe_detects_snr_and_band_cutoff() {
    use crate::dsp::rrc::PstnLineFilter;

    let clean = gen_vx1_wideband_comb(0.36);
    let clean_res = analyze_vx1_comb_samples(&clean[960..clean.len() - 960])
        .expect("clean V.X1 comb should be detected");
    assert!(
        clean_res.overall_snr_db > 40.0,
        "clean comb SNR too low: {:.1}",
        clean_res.overall_snr_db
    );
    assert!(clean_res.fmax_hz >= 19_000.0);
    assert_eq!(clean_res.recommended_tier(), Vx1Tier::T4Turbo80k);

    // 28 dB AWGN -> still locks T4Turbo80k.
    let mut snr28 = clean.clone();
    add_awgn(&mut snr28, 28.0, 1028);
    let res28 = analyze_vx1_comb_samples(&snr28[960..snr28.len() - 960])
        .expect("28 dB comb should be detected");
    assert!(
        (res28.overall_snr_db - 28.0).abs() < 3.0,
        "expected ~28 dB, got {:.1}",
        res28.overall_snr_db
    );
    assert_eq!(res28.recommended_tier(), Vx1Tier::T4Turbo80k);

    // 19 dB AWGN -> steps down to T2Wide32k (16-QAM).
    let mut snr19 = clean.clone();
    add_awgn(&mut snr19, 19.0, 1019);
    let res19 = analyze_vx1_comb_samples(&snr19[960..snr19.len() - 960])
        .expect("19 dB comb should be detected");
    assert!(
        (res19.overall_snr_db - 19.0).abs() < 3.0,
        "expected ~19 dB, got {:.1}",
        res19.overall_snr_db
    );
    assert_eq!(res19.recommended_tier(), Vx1Tier::T2Wide32k);

    // 13 dB AWGN -> steps down to T1Robust16k (QPSK).
    let mut snr13 = clean.clone();
    add_awgn(&mut snr13, 13.0, 1013);
    let res13 = analyze_vx1_comb_samples(&snr13[960..snr13.len() - 960])
        .expect("13 dB comb should be detected");
    assert_eq!(res13.recommended_tier(), Vx1Tier::T1Robust16k);

    // PSTN 300-3400 Hz voiceband filter -> detects steep cutoff and selects VbPstn4800.
    let mut pstn = PstnLineFilter::new(SAMPLE_RATE);
    let filtered: Vec<f32> = clean.iter().map(|&s| pstn.process(s)).collect();
    let res_pstn = analyze_vx1_comb_samples(&filtered[1920..filtered.len() - 960])
        .expect("PSTN-filtered comb should still be detected via low band");
    assert!(
        res_pstn.fmax_hz <= 4_000.0,
        "PSTN fmax should be <=4kHz, got {:.0}",
        res_pstn.fmax_hz
    );
    assert_eq!(res_pstn.recommended_tier(), Vx1Tier::VbPstn4800);
}
