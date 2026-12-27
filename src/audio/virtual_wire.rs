//! Real-time 48 kHz in-memory Virtual Wire audio bus with live AWGN SNR simulation.
//!
//! Allows full-stack testing, interactive constellation degradation demos, and automated
//! end-to-end tests without requiring BlackHole or audio hardware permissions.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::Stream;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::HeapRb;

use crate::audio::coreaudio::start_monitor_only_stream;
use crate::audio::wav_recorder::WavTap;
use crate::audio::{
    allocate_ring_pairs, g711_ulaw_decode, g711_ulaw_encode, AudioEndpoints, Decimator48To8,
    Interpolator8To48, LiveAudioParams, SoftAgc, AUDIO_RING_CAPACITY,
};
use crate::config::DuplexMode;
use crate::dsp::aec::{AcousticEchoCanceller, AecConfig, AecControl, RoomEchoChannel};
use crate::dsp::rrc::PstnLineFilter;
use crate::dsp::SAMPLE_RATE;

/// Pure-Rust ITU-T G.711 mu-law 8 kHz VoIP impairment stage.
///
/// Pipeline at 48 kHz:
/// `48 kHz -> 3.65 kHz linear-phase anti-alias LPF -> 6:1 downsample (8 kHz) ->`
/// `G.711 mu-law encode/decode -> 1:6 polyphase LP upsample (48 kHz)`.
#[derive(Clone, Debug)]
pub struct VoipG711Stage {
    decim: Decimator48To8,
    interp: Interpolator8To48,
    out_buf: [f32; 6],
    out_idx: usize,
}

impl Default for VoipG711Stage {
    fn default() -> Self {
        Self::new()
    }
}

impl VoipG711Stage {
    pub fn new() -> Self {
        Self {
            decim: Decimator48To8::new(),
            interp: Interpolator8To48::new(),
            out_buf: [0.0; 6],
            out_idx: 0,
        }
    }

    pub fn reset(&mut self) {
        self.decim.reset();
        self.interp.reset();
        self.out_buf = [0.0; 6];
        self.out_idx = 0;
    }

    /// Process one 48 kHz sample through the 8 kHz ITU-T G.711 mu-law VoIP codec chain.
    #[inline]
    pub fn process(&mut self, sample: f32) -> f32 {
        let y = self.out_buf[self.out_idx];
        self.out_idx += 1;
        if let Some(s8k) = self.decim.push(sample) {
            let code = g711_ulaw_encode(s8k);
            let quant = g711_ulaw_decode(code);
            self.out_buf = self.interp.push(quant);
            self.out_idx = 0;
        } else if self.out_idx >= 6 {
            self.out_idx = 0;
        }
        y
    }
}

/// Active Virtual Wire simulator session; dropping stops the pacing thread cleanly.
pub struct VirtualWireSession {
    pub label: String,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    _monitor_stream: Option<Stream>,
}

impl Drop for VirtualWireSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Start a real-time paced 48 kHz Virtual Wire bus.
///
/// Set `enable_speaker_monitor` to `false` inside automated unit tests to avoid opening
/// CoreAudio output streams.
#[allow(dead_code)]
pub fn start_virtual_wire(
    duplex: DuplexMode,
    params: LiveAudioParams,
    enable_speaker_monitor: bool,
) -> (VirtualWireSession, AudioEndpoints) {
    start_virtual_wire_with_tap(duplex, params, enable_speaker_monitor, None)
}

/// Start a real-time paced 48 kHz Virtual Wire bus with an optional lock-free stereo WAV tap.
pub fn start_virtual_wire_with_tap(
    duplex: DuplexMode,
    params: LiveAudioParams,
    enable_speaker_monitor: bool,
    wav_tap: Option<WavTap>,
) -> (VirtualWireSession, AudioEndpoints) {
    let (mut endpoints, mut tx0_c, mut tx1_c, mut rx0_p, mut rx1_p) = allocate_ring_pairs();

    let use_aec = duplex == DuplexMode::AecFullDuplexMono;
    let aec_caller_ctrl = if use_aec {
        let c = Arc::new(AecControl::new());
        endpoints.aec_caller = Some(c.clone());
        Some(c)
    } else {
        None
    };
    let aec_answerer_ctrl = if use_aec {
        let c = Arc::new(AecControl::new());
        endpoints.aec_answerer = Some(c.clone());
        Some(c)
    } else {
        None
    };

    let (mut mon_mix_p, monitor_stream) = if enable_speaker_monitor {
        let (p, c) = HeapRb::<f32>::new(AUDIO_RING_CAPACITY * 2).split();
        let stream = start_monitor_only_stream(c).map(|(s, _)| s);
        if stream.is_some() {
            (Some(p), stream)
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let is_mono = duplex.is_mono();

    let worker = thread::Builder::new()
        .name("virtual-wire-audio".to_string())
        .spawn(move || {
            let mut rng = StdRng::seed_from_u64(0x1995_0480);
            let mut pstn_ch0 = PstnLineFilter::new(SAMPLE_RATE);
            let mut pstn_ch1 = PstnLineFilter::new(SAMPLE_RATE);
            let mut voip_ch0 = VoipG711Stage::new();
            let mut voip_ch1 = VoipG711Stage::new();
            let mut prev_voip_on = false;
            let mut agc0 = SoftAgc::default();
            let mut agc1 = SoftAgc::default();
            let mut aec_caller = if use_aec {
                Some(AcousticEchoCanceller::new(AecConfig::default()))
            } else {
                None
            };
            let mut aec_answerer = if use_aec {
                Some(AcousticEchoCanceller::new(AecConfig::default()))
            } else {
                None
            };
            let mut aec_pub_tick: u32 = 0;
            let mut active_room_delay_ms = params.get_room_echo_delay_ms();
            let mut room_sim: Option<(
                RoomEchoChannel,
                RoomEchoChannel,
                RoomEchoChannel,
                RoomEchoChannel,
            )> = None;
            // Process in 5 ms blocks (240 frames at 48 kHz) for smooth low-latency pacing.
            const BLOCK: usize = 240;
            let block_dur = Duration::from_micros(5_000);
            let mut next_tick = Instant::now();

            // Nominal signal RMS of our modulated passband carrier (~0.42 RMS).
            const NOMINAL_SIG_RMS: f32 = 0.42;

            while !stop_flag.load(Ordering::Relaxed) {
                let now = Instant::now();
                if now < next_tick {
                    thread::sleep(next_tick - now);
                }
                next_tick += block_dur;
                if next_tick + Duration::from_millis(120) < Instant::now() {
                    next_tick = Instant::now();
                }

                let snr_db = params.get_snr_db();
                let sigma = if snr_db >= 50.0 {
                    0.0
                } else {
                    NOMINAL_SIG_RMS / 10.0f32.powf(snr_db / 20.0)
                };
                let pstn_on = params.get_pstn_filter();
                let voip_g711_on = params.get_voip_g711();
                if voip_g711_on && !prev_voip_on {
                    voip_ch0.reset();
                    voip_ch1.reset();
                }
                prev_voip_on = voip_g711_on;
                let mon_on = params.get_monitor_enabled();
                let mon_vol = params.get_monitor_volume();
                let rx_gain = params.get_rx_gain();
                let rx_agc = params.get_rx_agc();
                let room_echo_on = params.get_room_echo_enabled();
                let desired_delay_ms = params.get_room_echo_delay_ms();
                if is_mono && room_echo_on && (room_sim.is_none() || desired_delay_ms != active_room_delay_ms) {
                    active_room_delay_ms = desired_delay_ms;
                    room_sim = Some((
                        RoomEchoChannel::realistic_room(active_room_delay_ms as f32, 0.52, false),
                        RoomEchoChannel::realistic_room(active_room_delay_ms as f32, 0.52, true),
                        RoomEchoChannel::direct_acoustic_path(active_room_delay_ms as f32, 0.34),
                        RoomEchoChannel::direct_acoustic_path(active_room_delay_ms as f32, 0.34),
                    ));
                }
                let mut last_rms0 = 0.0f32;
                let mut last_rms1 = 0.0f32;
                let mut tap_ch0 = [0.0f32; BLOCK];
                let mut tap_ch1 = [0.0f32; BLOCK];

                if let (Some(ctrl), Some(dsp)) = (&aec_caller_ctrl, &mut aec_caller) {
                    match ctrl.take_cmd() {
                        AecControl::CMD_BEGIN_CAL => dsp.begin_calibration(),
                        AecControl::CMD_FINISH_TRAIN => {
                            dsp.finish_training();
                            ctrl.publish_metrics(&dsp.metrics());
                            ctrl.try_publish_ir(dsp.export_ir_preview(64));
                        }
                        _ => {}
                    }
                }
                if let (Some(ctrl), Some(dsp)) = (&aec_answerer_ctrl, &mut aec_answerer) {
                    match ctrl.take_cmd() {
                        AecControl::CMD_BEGIN_CAL => dsp.begin_calibration(),
                        AecControl::CMD_FINISH_TRAIN => {
                            dsp.finish_training();
                            ctrl.publish_metrics(&dsp.metrics());
                            ctrl.try_publish_ir(dsp.export_ir_preview(64));
                        }
                        _ => {}
                    }
                }

                for i in 0..BLOCK {
                    let s0 = tx0_c.try_pop().unwrap_or(0.0);
                    let s1 = tx1_c.try_pop().unwrap_or(0.0);

                    // Trig-free Marsaglia Polar AWGN (generates 2 Gaussian samples per ln+sqrt).
                    let (n0, n1) = if sigma > 0.0 {
                        loop {
                            let u: f32 = rng.gen::<f32>() * 2.0 - 1.0;
                            let v: f32 = rng.gen::<f32>() * 2.0 - 1.0;
                            let s = u * u + v * v;
                            if s > 1e-12 && s < 1.0 {
                                let m = (-2.0 * s.ln() / s).sqrt() * sigma;
                                break (u * m, v * m);
                            }
                        }
                    } else {
                        (0.0, 0.0)
                    };

                    let (mut out0, mut out1) = if is_mono {
                        if let Some((
                            ref mut echo_self_a,
                            ref mut echo_self_b,
                            ref mut far_a_to_b,
                            ref mut far_b_to_a,
                        )) = room_sim.as_mut().filter(|_| room_echo_on)
                        {
                            // Realistic two-endpoint acoustic room:
                            // - Each mic picks up strong multi-tap reverberant SELF-ECHO (0.72x, +3.5 dB)
                            //   PLUS delayed direct-path FAR-END arrival (0.48x) on the same mono channel!
                            let mic_b = (echo_self_b.process(s1) + far_a_to_b.process(s0) + n0)
                                .clamp(-1.0, 1.0);
                            let mic_a = (echo_self_a.process(s0) + far_b_to_a.process(s1) + n1)
                                .clamp(-1.0, 1.0);
                            (mic_b, mic_a)
                        } else {
                            let mono = ((s0 + s1) * 0.5 + n0).clamp(-1.0, 1.0);
                            (mono, mono)
                        }
                    } else {
                        ((s0 + n0).clamp(-1.0, 1.0), (s1 + n1).clamp(-1.0, 1.0))
                    };

                    if pstn_on {
                        out0 = pstn_ch0.process(out0).clamp(-1.0, 1.0);
                        out1 = if is_mono && !room_echo_on {
                            out0
                        } else {
                            pstn_ch1.process(out1).clamp(-1.0, 1.0)
                        };
                    }

                    if voip_g711_on {
                        out0 = voip_ch0.process(out0).clamp(-1.0, 1.0);
                        out1 = if is_mono && !room_echo_on {
                            out0
                        } else {
                            voip_ch1.process(out1).clamp(-1.0, 1.0)
                        };
                    }

                    tap_ch0[i] = out0;
                    tap_ch1[i] = out1;

                    // Pre-AGC Adaptive Acoustic Echo Cancellation (strictly BEFORE SoftAgc!).
                    // rx_ch0 = Answerer RX (cancel Answerer's own TX `s1`);
                    // rx_ch1 = Caller RX (cancel Caller's own TX `s0`).
                    let (pre_agc0, pre_agc1) = if use_aec {
                        let c_ans = aec_answerer
                            .as_mut()
                            .map(|d| d.process_sample(s1, out0))
                            .unwrap_or(out0);
                        let c_cal = aec_caller
                            .as_mut()
                            .map(|d| d.process_sample(s0, out1))
                            .unwrap_or(out1);
                        (c_ans, c_cal)
                    } else {
                        (out0, out1)
                    };

                    let (rx0, rms0) = agc0.process(pre_agc0, rx_gain, rx_agc);
                    let (rx1, rms1) = if is_mono && !use_aec && !room_echo_on {
                        (rx0, rms0)
                    } else {
                        agc1.process(pre_agc1, rx_gain, rx_agc)
                    };
                    last_rms0 = rms0;
                    last_rms1 = rms1;

                    let _ = rx0_p.try_push(rx0);
                    let _ = rx1_p.try_push(rx1);

                    if mon_on {
                        if let Some(ref mut mon_p) = mon_mix_p {
                            let ml = ((out0 * 0.72 + out1 * 0.28) * mon_vol).clamp(-0.95, 0.95);
                            let mr = ((out0 * 0.28 + out1 * 0.72) * mon_vol).clamp(-0.95, 0.95);
                            let _ = mon_p.try_push(ml);
                            let _ = mon_p.try_push(mr);
                        }
                    }
                }
                params.set_rx_rms(0, last_rms0);
                params.set_rx_rms(1, last_rms1);
                if let Some(ref tap) = wav_tap {
                    tap.push_stereo(&tap_ch0, &tap_ch1);
                }

                if use_aec {
                    aec_pub_tick = aec_pub_tick.wrapping_add(1);
                    if aec_pub_tick.is_multiple_of(20) {
                        let export_ir = aec_pub_tick.is_multiple_of(60)
                            && params.get_aec_ir_preview_requested();
                        if let (Some(ctrl), Some(dsp)) = (&aec_caller_ctrl, &mut aec_caller) {
                            ctrl.publish_metrics(&dsp.metrics());
                            if export_ir {
                                ctrl.try_publish_ir(dsp.export_ir_preview(64));
                            }
                        }
                        if let (Some(ctrl), Some(dsp)) = (&aec_answerer_ctrl, &mut aec_answerer) {
                            ctrl.publish_metrics(&dsp.metrics());
                            if export_ir {
                                ctrl.try_publish_ir(dsp.export_ir_preview(64));
                            }
                        }
                    }
                }
            }
        })
        .expect("Failed to spawn virtual wire thread");

    let label = format!("Virtual Wire Simulator ({} Hz)", SAMPLE_RATE);
    (
        VirtualWireSession {
            label,
            stop,
            worker: Some(worker),
            _monitor_stream: monitor_stream,
        },
        endpoints,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ModemPreset, NodeRole};
    use crate::dsp::framing::FLAG_IPV4;
    use crate::dsp::modem::build_tx_rx_modems;

    fn measure_tone_rms(stage: &mut VoipG711Stage, freq_hz: f32, amp: f32) -> (f64, f64) {
        stage.reset();
        let total = 12_000usize;
        let settle = 2_400usize;
        let mut in_sq = 0.0f64;
        let mut out_sq = 0.0f64;
        for n in 0..total {
            let x = amp * (std::f32::consts::TAU * freq_hz * n as f32 / SAMPLE_RATE as f32).sin();
            let y = stage.process(x);
            if n >= settle {
                in_sq += (x as f64) * (x as f64);
                out_sq += (y as f64) * (y as f64);
            }
        }
        let count = (total - settle) as f64;
        ((in_sq / count).sqrt(), (out_sq / count).sqrt())
    }

    #[test]
    fn voip_g711_stage_preserves_voiceband_attenuates_out_of_band_and_quantizes() {
        let mut stage = VoipG711Stage::new();

        // 1. Voiceband (< 3.4 kHz) tones pass cleanly with near-unity gain.
        for &f in &[500.0f32, 1_200.0, 2_400.0, 3_000.0] {
            let (in_rms, out_rms) = measure_tone_rms(&mut stage, f, 0.5);
            let gain_db = 20.0 * (out_rms / in_rms).log10();
            assert!(
                gain_db.abs() < 1.0,
                "VoipG711Stage voiceband gain error at {} Hz: {:.2} dB",
                f,
                gain_db
            );
        }

        // 2. Out-of-band energy (> 4.5 kHz) is strongly attenuated (> 30 dB).
        for &f in &[4_500.0f32, 6_000.0, 12_000.0] {
            let (in_rms, out_rms) = measure_tone_rms(&mut stage, f, 0.5);
            let atten_db = 20.0 * (in_rms / out_rms.max(1e-12)).log10();
            assert!(
                atten_db > 30.0,
                "VoipG711Stage out-of-band attenuation too weak at {} Hz: {:.1} dB",
                f,
                atten_db
            );
        }

        // 3. Authentic 8-bit mu-law quantization produces characteristic ~35-40 dB SQNR
        //    (measurable quantization noise vs pure linear filter, not transparent bypass).
        let mut linear_decim = Decimator48To8::new();
        let mut linear_interp = Interpolator8To48::new();
        let mut lin_buf = [0.0f32; 6];
        let mut lin_idx = 0usize;
        stage.reset();
        let mut sig_pow = 0.0f64;
        let mut qerr_pow = 0.0f64;
        for n in 0..12_000 {
            let x = 0.4 * (std::f32::consts::TAU * 1_004.0 * n as f32 / SAMPLE_RATE as f32).sin();
            let y_q = stage.process(x);
            let y_lin = lin_buf[lin_idx];
            lin_idx += 1;
            if let Some(s8k) = linear_decim.push(x) {
                lin_buf = linear_interp.push(s8k);
                lin_idx = 0;
            } else if lin_idx >= 6 {
                lin_idx = 0;
            }
            if n >= 2_400 {
                sig_pow += (y_lin as f64) * (y_lin as f64);
                let e = (y_q - y_lin) as f64;
                qerr_pow += e * e;
            }
        }
        let sqnr_db = 10.0 * (sig_pow / qerr_pow.max(1e-15)).log10();
        assert!(
            (32.0..=42.0).contains(&sqnr_db),
            "Expected authentic G.711 mu-law SQNR in 32..42 dB, got {:.2} dB",
            sqnr_db
        );

        // 4. Real voiceband modems (V.22bis & V.29) decode cleanly through 8 kHz G.711 VoIP.
        let payload = b"ITU-T G.711 mu-law 8 kHz VoIP channel modem survival verification!".to_vec();
        for &preset in &[ModemPreset::V22bis, ModemPreset::V29_9600] {
            let (mut tx, _) = build_tx_rx_modems(preset, NodeRole::Caller);
            let (_, mut rx) = build_tx_rx_modems(preset, NodeRole::Answerer);
            let mut ch = VoipG711Stage::new();

            let mut pcm = vec![0.0f32; 480];
            pcm.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload));
            pcm.extend(std::iter::repeat_n(0.0f32, 960));

            let impaired: Vec<f32> = pcm.into_iter().map(|s| ch.process(s)).collect();
            let res = rx.process_samples(&impaired);
            assert_eq!(
                res.frames.len(),
                1,
                "{:?} missed frame over VoipG711Stage",
                preset
            );
            assert!(
                res.frames[0].crc_ok,
                "{:?} CRC error over VoipG711Stage",
                preset
            );
            assert_eq!(res.frames[0].payload, payload);
        }
    }

    #[test]
    fn virtual_wire_with_tap_and_voip_g711_records_stereo_wav() {
        let unique = format!(
            "modem_tun_vw_tap_{}_{}.wav",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let path = std::env::temp_dir().join(unique);
        let (rec, tap) = crate::audio::wav_recorder::start_wav_recorder(&path)
            .expect("start_wav_recorder");

        let params = LiveAudioParams::new(false, 0.0, 55.0, false);
        params.set_voip_g711(true);
        assert!(params.get_voip_g711());

        let (vw, mut eps) =
            start_virtual_wire_with_tap(DuplexMode::StereoSplit, params, false, Some(tap));
        for i in 0..2_400 {
            let s0 = 0.5 * (std::f32::consts::TAU * 1_000.0 * i as f32 / SAMPLE_RATE as f32).sin();
            let s1 = 0.5 * (std::f32::consts::TAU * 1_800.0 * i as f32 / SAMPLE_RATE as f32).sin();
            let _ = eps.tx_ch0.try_push(s0);
            let _ = eps.tx_ch1.try_push(s1);
        }

        let mut got0 = 0usize;
        let deadline = Instant::now() + Duration::from_millis(300);
        while got0 < 1_920 && Instant::now() < deadline {
            while eps.rx_ch0.try_pop().is_some() {
                got0 += 1;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(got0 >= 1_920, "VirtualWire G.711 did not deliver expected samples: {}", got0);
        drop(vw);
        drop(rec);

        let bytes = std::fs::read(&path).expect("read recorded VW WAV");
        let _ = std::fs::remove_file(&path);
        assert!(bytes.len() > 44 + 1_920 * 4);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
    }
}
