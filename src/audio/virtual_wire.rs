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
use crate::audio::{
    allocate_ring_pairs, AudioEndpoints, LiveAudioParams, SoftAgc, AUDIO_RING_CAPACITY,
};
use crate::config::DuplexMode;
use crate::dsp::aec::{AcousticEchoCanceller, AecConfig, AecControl, RoomEchoChannel};
use crate::dsp::rrc::PstnLineFilter;
use crate::dsp::SAMPLE_RATE;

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
pub fn start_virtual_wire(
    duplex: DuplexMode,
    params: LiveAudioParams,
    enable_speaker_monitor: bool,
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

                for _ in 0..BLOCK {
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
