//! Cross-platform full-duplex host audio stream management using `cpal`
//! (CoreAudio on macOS, WASAPI on Windows, ALSA/PipeWire/PulseAudio on Linux).
//!
//! Features:
//! - Independent output (speaker/TX) and input (microphone/RX) device selection
//! - Automatic native sample-rate adaptation (`44.1 / 48 / 96 kHz` <-> internal `48 kHz`)
//! - Automatic `f32` / `i16` sample format fallback
//! - Full-gain single-node mono fan-out + live RX gain / soft AGC / VU metering

use std::sync::Arc;

use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{SampleFormat, Stream};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::HeapRb;

use crate::audio::wav_recorder::WavTap;
use crate::audio::{
    allocate_ring_pairs, AudioEndpoints, DcBlocker, LiveAudioParams, RxOverrunTracker, SoftAgc,
    TxUnderrunDetector, AUDIO_RING_CAPACITY,
};
use crate::config::DuplexMode;
use crate::dsp::aec::{AcousticEchoCanceller, AecConfig, AecControl};
use crate::dsp::SAMPLE_RATE;


pub use super::devices::{list_audio_devices, AudioDeviceInventory};
use super::devices::{
    find_input_device, find_monitor_speaker, find_output_device, is_virtual_loopback_name,
    negotiate_input_config, negotiate_output_config,
};
pub use super::resampler::StreamingResampler;

/// Holds active host audio streams alive; dropping stops playback and capture cleanly.
pub struct CoreAudioSession {
    pub device_label: String,
    pub monitor_label: Option<String>,
    _output_stream: Stream,
    _input_stream: Stream,
    _monitor_stream: Option<Stream>,
}


/// Start full-duplex cross-platform host audio streams with independent TX/RX device selection,
/// automatic sample-rate conversion, and optional speaker monitoring.
#[allow(dead_code)]
pub fn start_coreaudio(
    preferred_output: Option<&str>,
    preferred_input: Option<&str>,
    duplex: DuplexMode,
    is_loopback: bool,
    params: LiveAudioParams,
) -> Result<(CoreAudioSession, AudioEndpoints), String> {
    start_coreaudio_with_tap(
        preferred_output,
        preferred_input,
        duplex,
        is_loopback,
        params,
        None,
    )
}

/// Start full-duplex cross-platform host audio streams with an optional lock-free stereo WAV tap.
pub fn start_coreaudio_with_tap(
    preferred_output: Option<&str>,
    preferred_input: Option<&str>,
    duplex: DuplexMode,
    is_loopback: bool,
    params: LiveAudioParams,
    wav_tap: Option<WavTap>,
) -> Result<(CoreAudioSession, AudioEndpoints), String> {
    let (out_dev, out_name) = find_output_device(preferred_output, is_loopback)
        .ok_or_else(|| "No audio output device found".to_string())?;
    let (in_dev, in_name) = find_input_device(preferred_input, &out_name, is_loopback)
        .ok_or_else(|| "No audio input device found".to_string())?;

    let (out_config, out_fmt) = negotiate_output_config(&out_dev)?;
    let (in_config, in_fmt) = negotiate_input_config(&in_dev)?;

    let out_sr = out_config.sample_rate;
    let in_sr = in_config.sample_rate;
    let out_channels = out_config.channels as usize;
    let in_channels = in_config.channels as usize;

    let (mut endpoints, mut tx0_c, mut tx1_c, mut rx0_p, mut rx1_p) = allocate_ring_pairs();
    let (mut mon_mix_p, mut mon_mix_c) = HeapRb::<f32>::new(AUDIO_RING_CAPACITY * 2).split();

    let use_aec = duplex == DuplexMode::AecFullDuplexMono;
    let (mut aec_ref0_p, mut aec_ref0_c) = HeapRb::<f32>::new(16_384).split();
    let (mut aec_ref1_p, mut aec_ref1_c) = HeapRb::<f32>::new(16_384).split();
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

    let params_out = params.clone();
    let is_mono = duplex.is_mono();
    let mut resamp_out0 = (out_sr != SAMPLE_RATE).then(|| StreamingResampler::new(SAMPLE_RATE, out_sr));
    let mut resamp_out1 = (out_sr != SAMPLE_RATE).then(|| StreamingResampler::new(SAMPLE_RATE, out_sr));
    let mut tx_det0 = TxUnderrunDetector::default();
    let mut tx_det1 = TxUnderrunDetector::default();
    let (mut tap_tx0_p, mut tap_tx0_c) = if wav_tap.is_some() {
        let (p, c) = HeapRb::<f32>::new(8_192).split();
        (Some(p), Some(c))
    } else {
        (None, None)
    };
    let (mut tap_tx1_p, mut tap_tx1_c) = if wav_tap.is_some() {
        let (p, c) = HeapRb::<f32>::new(8_192).split();
        (Some(p), Some(c))
    } else {
        (None, None)
    };

    let mut produce_out_frame = move || -> (f32, f32) {
        let s0 = if let Some(ref mut rs) = resamp_out0 {
            rs.next_dst(|| {
                let v = tx_det0.on_pop(tx0_c.try_pop(), &params_out);
                if use_aec {
                    let _ = aec_ref0_p.try_push(v);
                }
                if let Some(ref mut p) = tap_tx0_p {
                    let _ = p.try_push(v);
                }
                v
            })
        } else {
            let v = tx_det0.on_pop(tx0_c.try_pop(), &params_out);
            if use_aec {
                let _ = aec_ref0_p.try_push(v);
            }
            if let Some(ref mut p) = tap_tx0_p {
                let _ = p.try_push(v);
            }
            v
        };
        let s1 = if let Some(ref mut rs) = resamp_out1 {
            rs.next_dst(|| {
                let v = tx_det1.on_pop(tx1_c.try_pop(), &params_out);
                if use_aec {
                    let _ = aec_ref1_p.try_push(v);
                }
                if let Some(ref mut p) = tap_tx1_p {
                    let _ = p.try_push(v);
                }
                v
            })
        } else {
            let v = tx_det1.on_pop(tx1_c.try_pop(), &params_out);
            if use_aec {
                let _ = aec_ref1_p.try_push(v);
            }
            if let Some(ref mut p) = tap_tx1_p {
                let _ = p.try_push(v);
            }
            v
        };

        let line0 = s0.clamp(-1.0, 1.0);
        let line1 = s1.clamp(-1.0, 1.0);

        if params_out.get_monitor_enabled() {
            let mon_vol = params_out.get_monitor_volume();
            let ml = ((line0 * 0.72 + line1 * 0.28) * mon_vol).clamp(-0.95, 0.95);
            let mr = ((line0 * 0.28 + line1 * 0.72) * mon_vol).clamp(-0.95, 0.95);
            let _ = mon_mix_p.try_push(ml);
            let _ = mon_mix_p.try_push(mr);
        }

        if is_mono || out_channels == 1 {
            // In single-node acoustic mode only one of (s0, s1) is driven: keep full 0 dB gain!
            let mono = if is_loopback {
                ((s0 + s1) * 0.5).clamp(-1.0, 1.0)
            } else {
                (s0 + s1).clamp(-1.0, 1.0)
            };
            (mono, mono)
        } else {
            (line0, line1)
        }
    };

    let output_stream = match out_fmt {
        SampleFormat::I16 => out_dev.build_output_stream(
            out_config,
            move |data: &mut [i16], _: &cpal::OutputCallbackInfo| {
                for frame in data.chunks_exact_mut(out_channels) {
                    let (l, r) = produce_out_frame();
                    let li = (l * i16::MAX as f32) as i16;
                    let ri = (r * i16::MAX as f32) as i16;
                    if is_mono || out_channels == 1 {
                        for s in frame.iter_mut() {
                            *s = li;
                        }
                    } else {
                        frame[0] = li;
                        frame[1] = ri;
                        for s in frame.iter_mut().skip(2) {
                            *s = 0;
                        }
                    }
                }
            },
            |err| tracing::warn!("Audio output stream error: {}", err),
            None,
        ),
        _ => out_dev.build_output_stream(
            out_config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                for frame in data.chunks_exact_mut(out_channels) {
                    let (l, r) = produce_out_frame();
                    if is_mono || out_channels == 1 {
                        for s in frame.iter_mut() {
                            *s = l;
                        }
                    } else {
                        frame[0] = l;
                        frame[1] = r;
                        for s in frame.iter_mut().skip(2) {
                            *s = 0.0;
                        }
                    }
                }
            },
            |err| tracing::warn!("Audio output stream error: {}", err),
            None,
        ),
    }
    .map_err(|e| format!("Failed to build output stream on '{}' ({} Hz): {}", out_name, out_sr, e))?;

    let params_in = params.clone();
    let mut dc_rx0 = DcBlocker::new();
    let mut dc_rx1 = DcBlocker::new();
    let mut ov0 = RxOverrunTracker::new(is_loopback);
    let mut ov1 = RxOverrunTracker::new(is_loopback);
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
    let mut resamp_in0 = (in_sr != SAMPLE_RATE).then(|| StreamingResampler::new(in_sr, SAMPLE_RATE));
    let mut resamp_in1 = (in_sr != SAMPLE_RATE && !is_mono && in_channels > 1)
        .then(|| StreamingResampler::new(in_sr, SAMPLE_RATE));
    let mut vu_tick: usize = 0;
    let mut tap_buf0 = [0.0f32; 256];
    let mut tap_buf1 = [0.0f32; 256];
    let mut tap_len0: usize = 0;
    let mut tap_len1: usize = 0;

    let mut consume_in_frame = move |raw0: f32, raw1: f32| {
        let user_gain = params_in.get_rx_gain();
        let agc_on = params_in.get_rx_agc();
        vu_tick = vu_tick.wrapping_add(1);
        let update_vu = vu_tick.is_multiple_of(256);

        if is_mono || in_channels == 1 {
            let mono_in = if in_channels >= 2 {
                (raw0 + raw1) * 0.5
            } else {
                raw0
            };
            let mut emit_mono = |raw_s: f32| {
                // Remove hardware mic / line-in DC bias strictly before VU, AGC, AEC, and RX rings.
                let s = dc_rx0.process(raw_s);

                if wav_tap.is_some() {
                    if let Some(ref mut c0) = tap_tx0_c {
                        while c0.occupied_len() > 4_096 {
                            let _ = c0.try_pop();
                        }
                    }
                    if let Some(ref mut c1) = tap_tx1_c {
                        while c1.occupied_len() > 4_096 {
                            let _ = c1.try_pop();
                        }
                    }
                    let t0 = tap_tx0_c.as_mut().and_then(|c| c.try_pop()).unwrap_or(0.0);
                    let t1 = tap_tx1_c.as_mut().and_then(|c| c.try_pop()).unwrap_or(0.0);
                    let local_tx = if is_loopback {
                        ((t0 + t1) * 0.5).clamp(-1.0, 1.0)
                    } else {
                        (t0 + t1).clamp(-1.0, 1.0)
                    };
                    if tap_len0 < tap_buf0.len() {
                        tap_buf0[tap_len0] = local_tx;
                        tap_buf1[tap_len0] = s;
                        tap_len0 += 1;
                    }
                    if tap_len0 >= 240 {
                        if let Some(ref tap) = wav_tap {
                            tap.push_stereo(&tap_buf0[..tap_len0], &tap_buf1[..tap_len0]);
                        }
                        tap_len0 = 0;
                    }
                }

                if use_aec {
                    if update_vu {
                        if let (Some(ctrl), Some(dsp)) = (&aec_caller_ctrl, &mut aec_caller) {
                            match ctrl.take_cmd() {
                                AecControl::CMD_BEGIN_CAL => {
                                    // Trim ref ring backlog down to <= 64 samples so bulk delay stays causal!
                                    while aec_ref0_c.occupied_len() > 64 {
                                        let _ = aec_ref0_c.try_pop();
                                    }
                                    dsp.begin_calibration();
                                }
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
                                AecControl::CMD_BEGIN_CAL => {
                                    while aec_ref1_c.occupied_len() > 64 {
                                        let _ = aec_ref1_c.try_pop();
                                    }
                                    dsp.begin_calibration();
                                }
                                AecControl::CMD_FINISH_TRAIN => {
                                    dsp.finish_training();
                                    ctrl.publish_metrics(&dsp.metrics());
                                    ctrl.try_publish_ir(dsp.export_ir_preview(64));
                                }
                                _ => {}
                            }
                        }
                    }

                    // Keep ref rings bounded if output ran ahead before AEC started.
                    while aec_ref0_c.occupied_len() > 4096 {
                        let _ = aec_ref0_c.try_pop();
                    }
                    while aec_ref1_c.occupied_len() > 4096 {
                        let _ = aec_ref1_c.try_pop();
                    }
                    let ref0 = aec_ref0_c.try_pop().unwrap_or(0.0);
                    let ref1 = aec_ref1_c.try_pop().unwrap_or(0.0);

                    // Pre-AGC AEC: cancel local TX reference strictly BEFORE SoftAgc!
                    let clean_ans = aec_answerer
                        .as_mut()
                        .map(|d| d.process_sample(ref1, s))
                        .unwrap_or(s);
                    let clean_cal = aec_caller
                        .as_mut()
                        .map(|d| d.process_sample(ref0, s))
                        .unwrap_or(s);

                    let (out0, rms0) = agc0.process(clean_ans, user_gain, agc_on);
                    let (out1, rms1) = agc1.process(clean_cal, user_gain, agc_on);
                    ov0.push(&mut rx0_p, out0, &params_in);
                    ov1.push(&mut rx1_p, out1, &params_in);
                    if update_vu {
                        params_in.set_rx_rms(0, rms0);
                        params_in.set_rx_rms(1, rms1);
                        if vu_tick.is_multiple_of(4096) {
                            let export_ir = vu_tick.is_multiple_of(12_288)
                                && params_in.get_aec_ir_preview_requested();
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
                } else {
                    let (out, rms) = agc0.process(s, user_gain, agc_on);
                    ov0.push(&mut rx0_p, out, &params_in);
                    ov1.push(&mut rx1_p, out, &params_in);
                    if update_vu {
                        params_in.set_rx_rms(0, rms);
                        params_in.set_rx_rms(1, rms);
                    }
                }
            };
            if let Some(ref mut rs) = resamp_in0 {
                rs.push_src(mono_in, emit_mono);
            } else {
                emit_mono(mono_in);
            }
        } else {
            let has_tap = wav_tap.is_some();
            let mut emit0 = |raw_s: f32| {
                let s = dc_rx0.process(raw_s);
                if has_tap && tap_len0 < tap_buf0.len() {
                    let t0 = if is_loopback {
                        0.0
                    } else {
                        if let Some(ref mut c0) = tap_tx0_c {
                            while c0.occupied_len() > 4_096 {
                                let _ = c0.try_pop();
                            }
                            c0.try_pop().unwrap_or(0.0)
                        } else {
                            0.0
                        }
                    };
                    tap_buf0[tap_len0] = (s + t0).clamp(-1.0, 1.0);
                    tap_len0 += 1;
                }
                let (out, rms) = agc0.process(s, user_gain, agc_on);
                ov0.push(&mut rx0_p, out, &params_in);
                if update_vu {
                    params_in.set_rx_rms(0, rms);
                }
            };
            let mut emit1 = |raw_s: f32| {
                let s = dc_rx1.process(raw_s);
                if has_tap && tap_len1 < tap_buf1.len() {
                    let t1 = if is_loopback {
                        0.0
                    } else {
                        if let Some(ref mut c1) = tap_tx1_c {
                            while c1.occupied_len() > 4_096 {
                                let _ = c1.try_pop();
                            }
                            c1.try_pop().unwrap_or(0.0)
                        } else {
                            0.0
                        }
                    };
                    tap_buf1[tap_len1] = (s + t1).clamp(-1.0, 1.0);
                    tap_len1 += 1;
                }
                let (out, rms) = agc1.process(s, user_gain, agc_on);
                ov1.push(&mut rx1_p, out, &params_in);
                if update_vu {
                    params_in.set_rx_rms(1, rms);
                }
            };
            if let Some(ref mut rs) = resamp_in0 {
                rs.push_src(raw0, emit0);
            } else {
                emit0(raw0);
            }
            if let Some(ref mut rs) = resamp_in1 {
                rs.push_src(raw1, emit1);
            } else {
                emit1(raw1);
            }
            let ready = tap_len0.min(tap_len1);
            if ready >= 240 {
                if let Some(ref tap) = wav_tap {
                    tap.push_stereo(&tap_buf0[..ready], &tap_buf1[..ready]);
                }
                if tap_len0 > ready {
                    tap_buf0.copy_within(ready..tap_len0, 0);
                }
                if tap_len1 > ready {
                    tap_buf1.copy_within(ready..tap_len1, 0);
                }
                tap_len0 -= ready;
                tap_len1 -= ready;
            }
        }
    };

    let input_stream = match in_fmt {
        SampleFormat::I16 => in_dev.build_input_stream(
            in_config,
            move |data: &[i16], _: &cpal::InputCallbackInfo| {
                let inv = 1.0 / (i16::MAX as f32);
                for frame in data.chunks_exact(in_channels) {
                    let r0 = frame[0] as f32 * inv;
                    let r1 = if in_channels >= 2 {
                        frame[1] as f32 * inv
                    } else {
                        r0
                    };
                    consume_in_frame(r0, r1);
                }
            },
            |err| tracing::warn!("Audio input stream error: {}", err),
            None,
        ),
        _ => in_dev.build_input_stream(
            in_config,
            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                for frame in data.chunks_exact(in_channels) {
                    let r0 = frame[0];
                    let r1 = if in_channels >= 2 { frame[1] } else { r0 };
                    consume_in_frame(r0, r1);
                }
            },
            |err| tracing::warn!("Audio input stream error: {}", err),
            None,
        ),
    }
    .map_err(|e| format!("Failed to build input stream on '{}' ({} Hz): {}", in_name, in_sr, e))?;

    output_stream
        .play()
        .map_err(|e| format!("Failed to start output stream: {}", e))?;
    input_stream
        .play()
        .map_err(|e| format!("Failed to start input stream: {}", e))?;

    // Open optional speaker monitor stream only when TX output is a silent virtual cable (not already speakers!).
    let (monitor_stream, monitor_label) = if is_virtual_loopback_name(&out_name) {
        if let Some((mon_dev, mon_name)) = find_monitor_speaker(&out_name) {
            if let Ok((mon_cfg, mon_fmt)) = negotiate_output_config(&mon_dev) {
                let mon_sr = mon_cfg.sample_rate;
                let mon_chs = mon_cfg.channels as usize;
                let mut ml_rs = (mon_sr != SAMPLE_RATE)
                    .then(|| StreamingResampler::new(SAMPLE_RATE, mon_sr));
                let mut mr_rs = (mon_sr != SAMPLE_RATE)
                    .then(|| StreamingResampler::new(SAMPLE_RATE, mon_sr));
                let mut next_mon = move || -> (f32, f32) {
                    if let (Some(ref mut lrs), Some(ref mut rrs)) = (&mut ml_rs, &mut mr_rs) {
                        let l = lrs.next_dst(|| {
                            let v = mon_mix_c.try_pop().unwrap_or(0.0);
                            let _ = mon_mix_c.try_pop();
                            v
                        });
                        let r = rrs.next_dst(|| l);
                        (l, r)
                    } else {
                        let l = mon_mix_c.try_pop().unwrap_or(0.0);
                        let r = mon_mix_c.try_pop().unwrap_or(0.0);
                        (l, r)
                    }
                };
                let built = match mon_fmt {
                    SampleFormat::I16 => mon_dev.build_output_stream(
                        mon_cfg,
                        move |data: &mut [i16], _: &cpal::OutputCallbackInfo| {
                            for frame in data.chunks_exact_mut(mon_chs) {
                                let (ml, mr) = next_mon();
                                if mon_chs == 1 {
                                    frame[0] = (((ml + mr) * 0.5) * i16::MAX as f32) as i16;
                                } else {
                                    frame[0] = (ml * i16::MAX as f32) as i16;
                                    frame[1] = (mr * i16::MAX as f32) as i16;
                                    for s in frame.iter_mut().skip(2) {
                                        *s = 0;
                                    }
                                }
                            }
                        },
                        |err| tracing::warn!("Monitor speaker stream error: {}", err),
                        None,
                    ),
                    _ => mon_dev.build_output_stream(
                        mon_cfg,
                        move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                            for frame in data.chunks_exact_mut(mon_chs) {
                                let (ml, mr) = next_mon();
                                if mon_chs == 1 {
                                    frame[0] = (ml + mr) * 0.5;
                                } else {
                                    frame[0] = ml;
                                    frame[1] = mr;
                                    for s in frame.iter_mut().skip(2) {
                                        *s = 0.0;
                                    }
                                }
                            }
                        },
                        |err| tracing::warn!("Monitor speaker stream error: {}", err),
                        None,
                    ),
                };
                match built {
                    Ok(stream) if stream.play().is_ok() => (Some(stream), Some(mon_name)),
                    _ => (None, None),
                }
            } else {
                (None, None)
            }
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    let host_tag = if cfg!(target_os = "macos") {
        "CoreAudio"
    } else if cfg!(target_os = "windows") {
        "WASAPI"
    } else {
        "Audio"
    };
    let rate_note = if out_sr == in_sr {
        format!("{} Hz", out_sr)
    } else {
        format!("OUT {} Hz / IN {} Hz", out_sr, in_sr)
    };
    let device_label = if out_name == in_name {
        format!("{}: {} ({})", host_tag, out_name, rate_note)
    } else {
        format!(
            "{}: OUT={} | IN={} ({})",
            host_tag, out_name, in_name, rate_note
        )
    };

    Ok((
        CoreAudioSession {
            device_label,
            monitor_label,
            _output_stream: output_stream,
            _input_stream: input_stream,
            _monitor_stream: monitor_stream,
        },
        endpoints,
    ))
}

/// Start a standalone speaker monitor stream used by Virtual Wire mode so handshake SFX
/// and simulated modem tones remain audible even without a virtual cable.
pub fn start_monitor_only_stream(
    mut mon_mix_c: ringbuf::HeapCons<f32>,
) -> Option<(Stream, String)> {
    let (mon_dev, mon_name) = find_monitor_speaker("")?;
    let (mon_cfg, mon_fmt) = negotiate_output_config(&mon_dev).ok()?;
    let mon_sr = mon_cfg.sample_rate;
    let mon_chs = mon_cfg.channels as usize;
    let mut ml_rs = (mon_sr != SAMPLE_RATE).then(|| StreamingResampler::new(SAMPLE_RATE, mon_sr));
    let mut next_mon = move || -> (f32, f32) {
        if let Some(ref mut rs) = ml_rs {
            let l = rs.next_dst(|| {
                let v = mon_mix_c.try_pop().unwrap_or(0.0);
                let _ = mon_mix_c.try_pop();
                v
            });
            (l, l)
        } else {
            let l = mon_mix_c.try_pop().unwrap_or(0.0);
            let r = mon_mix_c.try_pop().unwrap_or(0.0);
            (l, r)
        }
    };
    let stream = match mon_fmt {
        SampleFormat::I16 => mon_dev
            .build_output_stream(
                mon_cfg,
                move |data: &mut [i16], _: &cpal::OutputCallbackInfo| {
                    for frame in data.chunks_exact_mut(mon_chs) {
                        let (ml, mr) = next_mon();
                        if mon_chs == 1 {
                            frame[0] = (((ml + mr) * 0.5) * i16::MAX as f32) as i16;
                        } else {
                            frame[0] = (ml * i16::MAX as f32) as i16;
                            frame[1] = (mr * i16::MAX as f32) as i16;
                            for s in frame.iter_mut().skip(2) {
                                *s = 0;
                            }
                        }
                    }
                },
                |err| tracing::warn!("VirtualWire monitor stream error: {}", err),
                None,
            )
            .ok()?,
        _ => mon_dev
            .build_output_stream(
                mon_cfg,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    for frame in data.chunks_exact_mut(mon_chs) {
                        let (ml, mr) = next_mon();
                        if mon_chs == 1 {
                            frame[0] = (ml + mr) * 0.5;
                        } else {
                            frame[0] = ml;
                            frame[1] = mr;
                            for s in frame.iter_mut().skip(2) {
                                *s = 0.0;
                            }
                        }
                    }
                },
                |err| tracing::warn!("VirtualWire monitor stream error: {}", err),
                None,
            )
            .ok()?,
    };
    stream.play().ok()?;
    Some((stream, mon_name))
}
