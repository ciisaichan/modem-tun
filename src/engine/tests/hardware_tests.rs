use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::bounded;
use ringbuf::traits::Consumer;

use crate::audio::coreaudio::start_coreaudio;
use crate::audio::LiveAudioParams;
use crate::config::{DuplexMode, HandshakeStyle, ModemPreset, NodeRole, Vx1Tier, Vx2Profile};
use crate::dsp::framing::{FLAG_IPV4, FLAG_TEST};
use crate::dsp::modem::{ModemDemodulator, ModemModulator};
use crate::engine::lifecycle::{spawn_node_lifecycle, spawn_node_lifecycle_with_options};
use crate::engine::tx_worker::push_samples_blocking;
use crate::engine::{LinkOptions, TxPacket};
use crate::telemetry::{LinkState, NodeTelemetry, SharedTelemetry};

#[test]
fn hw_loopback_probe_and_vx1_vs_vx2() {
    let (Ok(out_dev), Ok(in_dev)) = (
        std::env::var("MODEM_TUN_HW_OUT"),
        std::env::var("MODEM_TUN_HW_IN"),
    ) else {
        return;
    };

    use crate::dsp::handshake::{analyze_vx1_comb_samples, gen_vx1_wideband_comb};
    use crate::dsp::ofdm::{
        analyze_vx2_sounder, gen_vx2_sounder, OfdmDemodulator, OfdmModulator,
    };
    use crate::dsp::qam::{QamDemodulator, QamModulator, QamProfile};

    let params = LiveAudioParams::new(false, 0.0, 55.0, false);
    let (ca, mut eps) = start_coreaudio(
        Some(&out_dev),
        Some(&in_dev),
        DuplexMode::StereoSplit,
        true,
        params.clone(),
    )
    .expect("Failed to open hardware audio loopback");
    println!("HW Audio Opened: {}", ca.device_label);

    // Flush initial capture startup transient (300 ms).
    thread::sleep(Duration::from_millis(300));
    while eps.rx_ch0.try_pop().is_some() {}
    while eps.rx_ch1.try_pop().is_some() {}

    let stop = Arc::new(AtomicBool::new(false));

    // 1. Measure physical channel transfer function & SNR on Ch0 and Ch1 using V.X2 sounder
    //    (push both channels sequentially per chunk so neither channel stalls or shifts!).
    let sounder = gen_vx2_sounder();
    let mut tx_snd = vec![0.0f32; 4800];
    tx_snd.extend_from_slice(&sounder);
    tx_snd.extend(std::iter::repeat_n(0.0f32, 9600));
    push_samples_blocking(&mut eps.tx_ch0, &tx_snd, &stop);
    push_samples_blocking(&mut eps.tx_ch1, &tx_snd, &stop);
    thread::sleep(Duration::from_millis(750));

    let mut cap0 = Vec::new();
    let mut cap1 = Vec::new();
    while let Some(s) = eps.rx_ch0.try_pop() {
        cap0.push(s);
    }
    while let Some(s) = eps.rx_ch1.try_pop() {
        cap1.push(s);
    }
    let mut rec_vx2 = Vx2Profile::turbo_48k_1024qam();
    for (ch, cap) in [(0usize, &cap0), (1usize, &cap1)] {
        let peak = cap.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        let rms = (cap.iter().map(|s| s * s).sum::<f32>() / cap.len().max(1) as f32).sqrt();
        // Also find where peak energy starts in `cap` to check delay/truncation!
        let peak_idx = cap
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().partial_cmp(&b.1.abs()).unwrap())
            .map(|(i, _)| i)
            .unwrap_or(0);
        if let Some(probe) = analyze_vx2_sounder(cap) {
            let rec = probe.recommended_profile();
            if ch == 0 {
                rec_vx2 = rec;
            }
            println!(
                "CH{} Sounder: len={} peak={:.3}@{} rms={:.3} overall_snr={:.1}dB fmax={:.1}kHz -> {} (bits={:?} cp={})",
                ch,
                cap.len(),
                peak,
                peak_idx,
                rms,
                probe.overall_snr_db,
                probe.fmax_hz / 1000.0,
                rec.label(),
                rec.subband_bits,
                rec.cp_len,
            );
            println!(
                "  SB0..SB7 SNR(dB):   {:?}",
                probe.subband_snr_db.map(|v| (v * 10.0).round() / 10.0)
            );
            println!(
                "  SB0..SB7 Atten(dB): {:?}",
                probe.subband_atten_db.map(|v| (v * 10.0).round() / 10.0)
            );
        } else {
            println!(
                "CH{} Sounder NOT DETECTED (samples={}, peak={:.4}@{}, rms={:.4})",
                ch,
                cap.len(),
                peak,
                peak_idx,
                rms
            );
        }
    }

    // 1b. Measure V.X1 wideband comb probe on CH0 & CH1!
    while eps.rx_ch0.try_pop().is_some() {}
    while eps.rx_ch1.try_pop().is_some() {}
    let mut tx_comb = vec![0.0f32; 2400];
    tx_comb.extend_from_slice(&gen_vx1_wideband_comb(0.45));
    tx_comb.extend(std::iter::repeat_n(0.0f32, 4800));
    push_samples_blocking(&mut eps.tx_ch0, &tx_comb, &stop);
    push_samples_blocking(&mut eps.tx_ch1, &tx_comb, &stop);
    thread::sleep(Duration::from_millis(850));
    let mut comb0 = Vec::new();
    let mut comb1 = Vec::new();
    while let Some(s) = eps.rx_ch0.try_pop() {
        comb0.push(s);
    }
    while let Some(s) = eps.rx_ch1.try_pop() {
        comb1.push(s);
    }
    for (ch, buf) in [(0usize, &comb0), (1usize, &comb1)] {
        if let Some(p) = analyze_vx1_comb_samples(buf) {
            println!(
                "CH{} VX1-Comb: overall={:.1}dB [L:{:.1} M:{:.1} U:{:.1} X:{:.1}] fmax={:.1}kHz -> {:?}",
                ch,
                p.overall_snr_db,
                p.snr_low_db,
                p.snr_mid_db,
                p.snr_upper_db,
                p.snr_ultra_db,
                p.fmax_hz / 1000.0,
                p.recommended_tier(),
            );
        } else {
            println!("CH{} VX1-Comb NOT DETECTED (len={})", ch, buf.len());
        }
    }

    // 1c. Measure exact channel impulse response h[n] via a known MLS/Golay-like PRBS pulse!
    while eps.rx_ch0.try_pop().is_some() {}
    while eps.rx_ch1.try_pop().is_some() {}
    let prbs_len = 4096usize;
    let mut prbs = vec![0.0f32; prbs_len];
    let mut lfsr = 0xACE1u32;
    for s in &mut prbs {
        let bit = ((lfsr >> 0) ^ (lfsr >> 2) ^ (lfsr >> 3) ^ (lfsr >> 5)) & 1;
        lfsr = (lfsr >> 1) | (bit << 15);
        *s = if bit == 1 { 0.35 } else { -0.35 };
    }
    let mut tx_prbs = vec![0.0f32; 2400];
    tx_prbs.extend_from_slice(&prbs);
    tx_prbs.extend_from_slice(&prbs); // repeat twice for exact circular deconvolution!
    tx_prbs.extend(std::iter::repeat_n(0.0f32, 4800));
    push_samples_blocking(&mut eps.tx_ch0, &tx_prbs, &stop);
    push_samples_blocking(&mut eps.tx_ch1, &tx_prbs, &stop);
    thread::sleep(Duration::from_millis(550));
    let mut pr0 = Vec::new();
    let mut pr1 = Vec::new();
    while let Some(s) = eps.rx_ch0.try_pop() {
        pr0.push(s);
    }
    while let Some(s) = eps.rx_ch1.try_pop() {
        pr1.push(s);
    }
    for (ch, buf) in [(0usize, &pr0), (1usize, &pr1)] {
        if buf.len() > prbs_len + 400 {
            // Find peak cross-correlation lag of `prbs` inside `buf`.
            let mut best_lag = 0usize;
            let mut best_val = 0.0f32;
            let search_end = (buf.len() - prbs_len).min(12_000);
            for lag in 0..search_end {
                let mut acc = 0.0f32;
                for k in 0..512 {
                    acc += buf[lag + k] * prbs[k];
                }
                if acc.abs() > best_val {
                    best_val = acc.abs();
                    best_lag = lag;
                }
            }
            // Compute full 4096-tap impulse response around `best_lag` (-48..+96 samples).
            let mut h = Vec::new();
            let mut h_max = 1e-9f32;
            for off in -48isize..=96 {
                let base = (best_lag as isize + off).max(0) as usize;
                if base + prbs_len <= buf.len() {
                    let mut acc = 0.0f32;
                    for k in 0..prbs_len {
                        acc += buf[base + k] * prbs[k];
                    }
                    let v = acc / (prbs_len as f32 * 0.35 * 0.35);
                    h_max = h_max.max(v.abs());
                    h.push((off, v));
                }
            }
            let total_e: f32 = h.iter().map(|(_, v)| v * v).sum::<f32>().max(1e-9);
            let mut e_pm12 = 0.0f32;
            let mut e_pm24 = 0.0f32;
            let mut e_pm48 = 0.0f32;
            let mut peak_sign = 1.0f32;
            let mut sig_taps = Vec::new();
            for &(off, v) in &h {
                if off == 0 {
                    peak_sign = if v >= 0.0 { 1.0 } else { -1.0 };
                }
                if off.abs() <= 12 {
                    e_pm12 += v * v;
                }
                if off.abs() <= 24 {
                    e_pm24 += v * v;
                }
                if off.abs() <= 48 {
                    e_pm48 += v * v;
                }
                if v.abs() > h_max * 0.06 {
                    sig_taps.push((off, (v / h_max * 100.0).round() as i32));
                }
            }
            println!(
                "CH{} IR: lag={} peak_gain={:.3} sign={:+.0} E(±12)={:.1}% E(±24)={:.1}% E(±48)={:.1}%",
                ch,
                best_lag,
                h_max,
                peak_sign,
                e_pm12 / total_e * 100.0,
                e_pm24 / total_e * 100.0,
                e_pm48 / total_e * 100.0,
            );
            println!("  CH{} IR taps (>6% peak, off:pct): {:?}", ch, sig_taps);
        }
    }

    // 2. Test V.X1 tiers (T4 80k, T3 60k, T2 32k, T1 16k) with per-ring radial bias & spread!
    let payload: Vec<u8> = (0..576).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
    let test_tiers = [
        ("VX1-T4-80k", Vx1Tier::T4Turbo80k),
        ("VX1-T3-60k", Vx1Tier::T3HiFi60k),
        ("VX1-T2-32k", Vx1Tier::T2Wide32k),
        ("VX1-T1-16k", Vx1Tier::T1Robust16k),
    ];

    for (name, tier) in test_tiers {
        while eps.rx_ch0.try_pop().is_some() {}
        while eps.rx_ch1.try_pop().is_some() {}
        let prof = QamProfile::for_vx1_tier(tier);
        let mut tx0 = QamModulator::new(prof.clone());
        let mut rx0 = QamDemodulator::new(prof.clone());
        let mut rx1 = QamDemodulator::new(prof);

        let mut wave = vec![0.0f32; 2400];
        for _ in 0..5 {
            wave.extend_from_slice(&tx0.modulate_frame(FLAG_IPV4, &payload));
            wave.extend(std::iter::repeat_n(0.0f32, 2400));
        }
        wave.extend(std::iter::repeat_n(0.0f32, 4800));
        let dur_ms = (wave.len() as u64 * 1000) / 48_000 + 350;
        push_samples_blocking(&mut eps.tx_ch0, &wave, &stop);
        push_samples_blocking(&mut eps.tx_ch1, &wave, &stop);
        thread::sleep(Duration::from_millis(dur_ms));

        let mut r0 = Vec::new();
        let mut r1 = Vec::new();
        while let Some(s) = eps.rx_ch0.try_pop() {
            r0.push(s);
        }
        while let Some(s) = eps.rx_ch1.try_pop() {
            r1.push(s);
        }

        for (ch, rx_buf, demod) in [(0, &r0, &mut rx0), (1, &r1, &mut rx1)] {
            let mut ok = 0usize;
            let mut bad = 0usize;
            let mut hdr_err = 0u64;
            let mut locks = 0u64;
            let mut all_evms = Vec::new();
            let mut pts_all = Vec::new();
            for chnk in rx_buf.chunks(256) {
                let o = demod.process_samples(chnk);
                hdr_err += o.new_header_errors;
                locks += o.new_sync_locks;
                for pt in o.constellation_points {
                    all_evms.push(pt.evm);
                    pts_all.push(pt);
                }
                for f in o.frames {
                    if f.crc_ok && f.payload == payload {
                        ok += 1;
                    } else {
                        bad += 1;
                    }
                }
            }
            let mean_evm = if all_evms.is_empty() {
                99.9
            } else {
                all_evms.iter().sum::<f32>() / all_evms.len() as f32
            };
            let max_evm = all_evms.iter().copied().fold(0.0f32, f32::max);
            let head_evm = if all_evms.len() >= 60 {
                all_evms[..30].iter().sum::<f32>() / 30.0
            } else {
                mean_evm
            };
            let tail_evm = if all_evms.len() >= 60 {
                all_evms[all_evms.len() - 30..].iter().sum::<f32>() / 30.0
            } else {
                mean_evm
            };
            let rx_peak = rx_buf.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
            println!(
                "CH{} {:<12}: ok={}/5 bad={} hdr_err={} locks={} rx_pk={:.3} | evm_mean={:.1}% head={:.1}% tail={:.1}% max={:.1}% (pts={})",
                ch,
                name,
                ok,
                bad,
                hdr_err,
                locks,
                rx_peak,
                mean_evm * 100.0,
                head_evm * 100.0,
                tail_evm * 100.0,
                max_evm * 100.0,
                all_evms.len()
            );
            // For 32-Cross QAM, check radial compression: compare mean radius of outer points vs inner!
            if matches!(tier, Vx1Tier::T4Turbo80k | Vx1Tier::T3HiFi60k) && pts_all.len() > 100 {
                let mut inner_evm = 0.0f32;
                let mut inner_n = 0usize;
                let mut outer_evm = 0.0f32;
                let mut outer_n = 0usize;
                let mut outer_r_sum = 0.0f32;
                let mut bad_pts = 0usize;
                for p in &pts_all {
                    let r = (p.x / 0.86).hypot(p.y / 0.86);
                    if p.evm > 0.45 {
                        bad_pts += 1;
                    }
                    if r < 0.55 {
                        inner_evm += p.evm;
                        inner_n += 1;
                    } else if r > 0.82 {
                        outer_evm += p.evm;
                        outer_r_sum += r;
                        outer_n += 1;
                    }
                }
                println!(
                    "   -> inner_evm={:.1}% (n={}) | outer_evm={:.1}% outer_r_avg={:.3} (ideal ~0.94, n={}) | evm>45%: {}/{}",
                    inner_evm / inner_n.max(1) as f32 * 100.0,
                    inner_n,
                    outer_evm / outer_n.max(1) as f32 * 100.0,
                    outer_r_sum / outer_n.max(1) as f32,
                    outer_n,
                    bad_pts,
                    pts_all.len()
                );
            }
        }
    }

    // 3. Test V.X2 using the ACTUAL negotiated profile (`rec_vx2`) on the exact same hardware!
    while eps.rx_ch0.try_pop().is_some() {}
    while eps.rx_ch1.try_pop().is_some() {}
    let mut tx_v2 = OfdmModulator::new(rec_vx2);
    let mut rx_v2_0 = OfdmDemodulator::new(rec_vx2);
    let mut rx_v2_1 = OfdmDemodulator::new(rec_vx2);
    let mut wave2 = vec![0.0f32; 2400];
    for _ in 0..5 {
        wave2.extend_from_slice(&tx_v2.modulate_frame(FLAG_IPV4, &payload));
        wave2.extend(std::iter::repeat_n(0.0f32, 2400));
    }
    wave2.extend(std::iter::repeat_n(0.0f32, 4800));
    let dur_ms = (wave2.len() as u64 * 1000) / 48_000 + 350;
    push_samples_blocking(&mut eps.tx_ch0, &wave2, &stop);
    push_samples_blocking(&mut eps.tx_ch1, &wave2, &stop);
    thread::sleep(Duration::from_millis(dur_ms));
    let mut r0 = Vec::new();
    let mut r1 = Vec::new();
    while let Some(s) = eps.rx_ch0.try_pop() {
        r0.push(s);
    }
    while let Some(s) = eps.rx_ch1.try_pop() {
        r1.push(s);
    }
    for (ch, rx_buf, demod) in [(0, &r0, &mut rx_v2_0), (1, &r1, &mut rx_v2_1)] {
        let mut ok = 0usize;
        let mut bad = 0usize;
        let mut evm_sum = 0.0f32;
        let mut evm_cnt = 0usize;
        for chnk in rx_buf.chunks(256) {
            let o = demod.process_samples(chnk);
            for pt in o.constellation_points {
                evm_sum += pt.evm;
                evm_cnt += 1;
            }
            for f in o.frames {
                if f.crc_ok && f.payload == payload {
                    ok += 1;
                } else {
                    bad += 1;
                }
            }
        }
        println!(
            "CH{} VX2-NEG({}) : ok={}/5 bad={} | evm_mean={:.1}% (pts={})",
            ch,
            rec_vx2.label(),
            ok,
            bad,
            (evm_sum / evm_cnt.max(1) as f32) * 100.0,
            evm_cnt
        );
    }

    // 4. Sustained 20 x 576B burst test on VX1-T4-80k & VX1-T3-60k (both raw and with SoftAgc ON!).
    for (agc_on, agc_tag) in [(false, "AGC=OFF"), (true, "AGC=ON ")] {
        params.set_rx_agc(agc_on);
        thread::sleep(Duration::from_millis(80));
        for (name, tier) in [
            ("VX1-T4-80k", Vx1Tier::T4Turbo80k),
            ("VX1-T3-60k", Vx1Tier::T3HiFi60k),
        ] {
            while eps.rx_ch0.try_pop().is_some() {}
            while eps.rx_ch1.try_pop().is_some() {}
            let prof = QamProfile::for_vx1_tier(tier);
            let mut tx0 = QamModulator::new(prof.clone());
            let mut rx0 = QamDemodulator::new(prof.clone());
            let mut rx1 = QamDemodulator::new(prof);

            let mut wave = vec![0.0f32; 2400];
            for k in 0..20usize {
                let pkt: Vec<u8> = (0..576)
                    .map(|i| ((i * 37 + k * 53 + 11) & 0xFF) as u8)
                    .collect();
                wave.extend_from_slice(&tx0.modulate_frame(FLAG_IPV4, &pkt));
                wave.extend(std::iter::repeat_n(0.0f32, 960));
            }
            wave.extend(std::iter::repeat_n(0.0f32, 4800));
            let dur_ms = (wave.len() as u64 * 1000) / 48_000 + 350;
            // Push interleaved chunks into both channels so neither ringbuf fills up!
            let mut idx = 0usize;
            let mut r0 = Vec::new();
            let mut r1 = Vec::new();
            while idx < wave.len() {
                let end = (idx + 512).min(wave.len());
                push_samples_blocking(&mut eps.tx_ch0, &wave[idx..end], &stop);
                push_samples_blocking(&mut eps.tx_ch1, &wave[idx..end], &stop);
                while let Some(s) = eps.rx_ch0.try_pop() {
                    r0.push(s);
                }
                while let Some(s) = eps.rx_ch1.try_pop() {
                    r1.push(s);
                }
                idx = end;
            }
            let deadline = Instant::now() + Duration::from_millis(dur_ms + 300);
            while Instant::now() < deadline {
                while let Some(s) = eps.rx_ch0.try_pop() {
                    r0.push(s);
                }
                while let Some(s) = eps.rx_ch1.try_pop() {
                    r1.push(s);
                }
                thread::sleep(Duration::from_millis(10));
            }
            for (ch, rx_buf, demod) in [(0, &r0, &mut rx0), (1, &r1, &mut rx1)] {
                let mut ok = 0usize;
                let mut bad = 0usize;
                let mut hdr_err = 0u64;
                let mut evm_sum = 0.0f32;
                let mut evm_max = 0.0f32;
                let mut evm_cnt = 0usize;
                for chnk in rx_buf.chunks(256) {
                    let o = demod.process_samples(chnk);
                    hdr_err += o.new_header_errors;
                    for pt in o.constellation_points {
                        evm_sum += pt.evm;
                        evm_max = evm_max.max(pt.evm);
                        evm_cnt += 1;
                    }
                    for f in o.frames {
                        if f.crc_ok {
                            ok += 1;
                        } else {
                            bad += 1;
                        }
                    }
                }
                println!(
                    "BURST20 [{}] CH{} {:<10}: ok={}/20 bad={} hdr_err={} | evm_mean={:.1}% max={:.1}%",
                    agc_tag,
                    ch,
                    name,
                    ok,
                    bad,
                    hdr_err,
                    (evm_sum / evm_cnt.max(1) as f32) * 100.0,
                    evm_max * 100.0,
                );
            }
        }
    }
    params.set_rx_agc(false);

    // 5. Full live end-to-end V.X1-HS handshake + 10x576B bidirectional exchange via production engine!
    while eps.rx_ch0.try_pop().is_some() {}
    while eps.rx_ch1.try_pop().is_some() {}
    let tel = SharedTelemetry::new(
        NodeTelemetry::new("A", "10.66.0.1", "10.66.0.2"),
        Some(NodeTelemetry::new("B", "10.66.1.1", "10.66.1.2")),
    );
    tel.set_link_state(LinkState::Handshaking);
    let ready = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let (tx_a_s, tx_a_r) = bounded(32);
    let (tx_b_s, tx_b_r) = bounded(32);

    let ha = spawn_node_lifecycle(
        "hw-vx1-a",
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
        "hw-vx1-b",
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

    let hs_deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let snap = tel.snapshot();
        if snap.link_state == LinkState::Online {
            break;
        }
        if snap.link_state == LinkState::NoCarrier || Instant::now() > hs_deadline {
            stop.store(true, Ordering::Relaxed);
            let _ = ha.join();
            let _ = hb.join();
            panic!(
                "Live V.X1-HS handshake failed on hardware: state={:?} logs={:?}",
                snap.link_state, snap.logs
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
    let hs_snap = tel.snapshot();
    println!(
        "LIVE V.X1-HS ONLINE: tier={:?} A_snr={:?} B_snr={:?}",
        hs_snap.negotiated_vx1_tier,
        hs_snap.node_a.measured_snr_db,
        hs_snap.node_b.as_ref().and_then(|n| n.measured_snr_db),
    );

    // Pump 10 x 576B packets in BOTH directions simultaneously across the live hardware loopback!
    for k in 0..10usize {
        let pa: Vec<u8> = (0..576).map(|i| ((i + k * 13) & 0xFF) as u8).collect();
        let pb: Vec<u8> = (0..576)
            .map(|i| (255usize.wrapping_sub(i).wrapping_add(k * 29) & 0xFF) as u8)
            .collect();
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
    }
    let data_deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let snap = tel.snapshot();
        let ab_ok = snap
            .packets
            .iter()
            .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 576)
            .count();
        let ba_ok = snap
            .packets
            .iter()
            .filter(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 576)
            .count();
        if ab_ok >= 10 && ba_ok >= 10 {
            break;
        }
        if Instant::now() > data_deadline {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    let final_snap = tel.snapshot();
    let ab_ok = final_snap
        .packets
        .iter()
        .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 576)
        .count();
    let ba_ok = final_snap
        .packets
        .iter()
        .filter(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 576)
        .count();
    let a_crc = final_snap.node_a.crc_errors;
    let b_crc = final_snap.node_b.as_ref().map(|n| n.crc_errors).unwrap_or(0);
    println!(
        "LIVE V.X1 FULL-DUPLEX ({:?}): A->B={}/10 (B_crc_err={}) | B->A={}/10 (A_crc_err={})",
        final_snap.negotiated_vx1_tier, ab_ok, b_crc, ba_ok, a_crc
    );
    stop.store(true, Ordering::Relaxed);
    let _ = ha.join();
    let _ = hb.join();
    assert_eq!(ab_ok, 10, "A->B dropped packets on live hardware");
    assert_eq!(ba_ok, 10, "B->A dropped packets on live hardware");
    assert_eq!(a_crc, 0, "A CRC errors on live hardware");
    assert_eq!(b_crc, 0, "B CRC errors on live hardware");

    drop(ca);
}

#[test]
fn hw_aec_full_duplex_mono_and_vx2_sra_loopback() {
    let (Ok(out_dev), Ok(in_dev)) = (
        std::env::var("MODEM_TUN_HW_OUT"),
        std::env::var("MODEM_TUN_HW_IN"),
    ) else {
        return;
    };

    println!("=== LIVE HARDWARE TEST: OUT='{}' -> IN='{}' ===", out_dev, in_dev);

    // 1. Live Hardware 2-Wire AEC Full-Duplex Mono (`V.32 9600` & `V.X2 HyperOFDM`)!
    for &(label, preset, hs_style) in &[
        ("V.32 9600", ModemPreset::V32_9600, HandshakeStyle::Off),
        ("V.X2 HyperOFDM", ModemPreset::Vx2HyperOfdm, HandshakeStyle::Auto),
    ] {
        let params = LiveAudioParams::new(false, 0.0, 55.0, false);
        let (ca, eps) = start_coreaudio(
            Some(&out_dev),
            Some(&in_dev),
            DuplexMode::AecFullDuplexMono,
            true,
            params.clone(),
        )
        .expect("Failed to open hardware audio in AEC Mono mode");
        println!("[HW AEC {}] Opened: {}", label, ca.device_label);
        thread::sleep(Duration::from_millis(250));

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
            "hw-aec-a",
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
            "hw-aec-b",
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

        let online_dl = Instant::now() + Duration::from_secs(14);
        while tel.snapshot().link_state != LinkState::Online && Instant::now() < online_dl {
            thread::sleep(Duration::from_millis(30));
        }
        let snap_trn = tel.snapshot();
        println!(
            "[HW AEC {}] Post EC-TRN: state={:?} A(ERLE={:.1}dB D={:.1}ms) B(ERLE={:.1}dB D={:.1}ms)",
            label,
            snap_trn.link_state,
            snap_trn.node_a.aec_erle_db,
            snap_trn.node_a.aec_delay_ms,
            snap_trn.node_b.as_ref().unwrap().aec_erle_db,
            snap_trn.node_b.as_ref().unwrap().aec_delay_ms
        );

        // Send 4 simultaneous bidirectional frames over real hardware mono cable!
        for k in 0..4usize {
            let pa: Vec<u8> = (0..180).map(|i| ((i * 19 + k * 23 + 3) & 0xFF) as u8).collect();
            let pb: Vec<u8> = (0..180).map(|i| ((i * 31 + k * 41 + 7) & 0xFF) as u8).collect();
            let _ = tx_a_s.send(TxPacket {
                flags: FLAG_TEST,
                payload: pa,
            });
            let _ = tx_b_s.send(TxPacket {
                flags: FLAG_TEST,
                payload: pb,
            });
            thread::sleep(Duration::from_millis(80));
        }

        let wait_dl = Instant::now() + Duration::from_secs(4);
        while Instant::now() < wait_dl {
            let s = tel.snapshot();
            let ab = s
                .packets
                .iter()
                .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 180)
                .count();
            let ba = s
                .packets
                .iter()
                .filter(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 180)
                .count();
            if ab >= 4 && ba >= 4 {
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }

        let s = tel.snapshot();
        let ab = s
            .packets
            .iter()
            .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 180)
            .count();
        let ba = s
            .packets
            .iter()
            .filter(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 180)
            .count();
        println!(
            "[HW AEC {}] Result: A->B={}/4 B->A={}/4 | EVM=({:.1}%,{:.1}%) | CRC_ERR=({},{}) | Retx=({},{}) | SRA=({},{})",
            label,
            ab,
            ba,
            s.node_b.as_ref().unwrap().evm_rms_percent,
            s.node_a.evm_rms_percent,
            s.node_b.as_ref().unwrap().crc_errors,
            s.node_a.crc_errors,
            s.node_a.v42_retransmits,
            s.node_b.as_ref().unwrap().v42_retransmits,
            s.node_a.sra_switches,
            s.node_b.as_ref().unwrap().sra_switches,
        );
        for line in s.logs.iter() {
            if line.contains("AEC") || line.contains("SRA") || line.contains("ONLINE") {
                println!("  LOG: {}", line);
            }
        }

        stop.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();
        drop(ca);
        thread::sleep(Duration::from_millis(150));
    }

    // 2. Live Hardware Stereo Split V.X2 HyperOFDM + Live Handshake + Dynamic SRA!
    {
        let params = LiveAudioParams::new(false, 0.0, 55.0, false);
        let (ca, eps) = start_coreaudio(
            Some(&out_dev),
            Some(&in_dev),
            DuplexMode::StereoSplit,
            true,
            params.clone(),
        )
        .expect("Failed to open hardware stereo loopback");
        thread::sleep(Duration::from_millis(250));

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
            sra_enabled: true,
            ..LinkOptions::default()
        };

        let ha = spawn_node_lifecycle_with_options(
            "hw-sra-a",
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
            None,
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
            "hw-sra-b",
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
            None,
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

        let dl = Instant::now() + Duration::from_secs(12);
        while tel.snapshot().link_state != LinkState::Online && Instant::now() < dl {
            thread::sleep(Duration::from_millis(30));
        }
        for k in 0..8usize {
            let pkt: Vec<u8> = (0..576).map(|i| ((i * 53 + k * 29 + 7) & 0xFF) as u8).collect();
            let _ = tx_a_s.send(TxPacket {
                flags: FLAG_TEST,
                payload: pkt.clone(),
            });
            let _ = tx_b_s.send(TxPacket {
                flags: FLAG_TEST,
                payload: pkt,
            });
            thread::sleep(Duration::from_millis(120));
        }
        let wait_sra_dl = Instant::now() + Duration::from_secs(5);
        while Instant::now() < wait_sra_dl {
            let s = tel.snapshot();
            let ab = s
                .packets
                .iter()
                .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 576)
                .count();
            let ba = s
                .packets
                .iter()
                .filter(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 576)
                .count();
            if ab >= 8 && ba >= 8 {
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
        let s = tel.snapshot();
        let ab = s
            .packets
            .iter()
            .filter(|p| p.direction == "A->B" && p.crc_ok && p.size_bytes == 576)
            .count();
        let ba = s
            .packets
            .iter()
            .filter(|p| p.direction == "B->A" && p.crc_ok && p.size_bytes == 576)
            .count();
        println!(
            "[HW V.X2+SRA Stereo] state={:?} neg={:?} | A->B={}/8 B->A={}/8 | CRC_ERR=({},{}) | Retx=({},{}) | SRA=({},{}) | A_tx={:?} B_tx={:?}",
            s.link_state,
            s.negotiated_vx2_profile.map(|p| p.label()),
            ab,
            ba,
            s.node_b.as_ref().unwrap().crc_errors,
            s.node_a.crc_errors,
            s.node_a.v42_retransmits,
            s.node_b.as_ref().unwrap().v42_retransmits,
            s.node_a.sra_switches,
            s.node_b.as_ref().unwrap().sra_switches,
            s.node_a.tx_vx2_profile.map(|p| p.label()),
            s.node_b.as_ref().unwrap().tx_vx2_profile.map(|p| p.label()),
        );
        println!(
            "  SB0..SB7 Live SNR(A RX): {:?}",
            s.node_a.subband_snr_db.map(|v| (v * 10.0).round() / 10.0)
        );
        stop.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();
        drop(ca);
    }
}
