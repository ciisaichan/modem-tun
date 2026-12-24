//! Native macOS CoreAudio full-duplex stream management using `cpal` and lock-free ring buffers.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleRate, Stream, StreamConfig};
use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::HeapRb;

use crate::audio::{allocate_ring_pairs, AudioEndpoints, LiveAudioParams, AUDIO_RING_CAPACITY};
use crate::config::DuplexMode;
use crate::dsp::SAMPLE_RATE;

/// Discovered CoreAudio device names for display in the GUI device selector.
#[derive(Clone, Debug, Default)]
pub struct AudioDeviceInventory {
    pub input_devices: Vec<String>,
    pub output_devices: Vec<String>,
    /// Devices that appear in both input and output lists (e.g., `BlackHole 2ch`).
    pub duplex_devices: Vec<String>,
}

/// Query available CoreAudio devices on this Mac.
pub fn list_audio_devices() -> AudioDeviceInventory {
    let host = cpal::default_host();
    let mut inv = AudioDeviceInventory::default();

    if let Ok(inputs) = host.input_devices() {
        for dev in inputs {
            if let Ok(desc) = dev.description() {
                inv.input_devices.push(desc.name().to_string());
            }
        }
    }
    if let Ok(outputs) = host.output_devices() {
        for dev in outputs {
            if let Ok(desc) = dev.description() {
                inv.output_devices.push(desc.name().to_string());
            }
        }
    }
    for name in &inv.output_devices {
        if inv.input_devices.iter().any(|i| i == name) && !inv.duplex_devices.contains(name) {
            inv.duplex_devices.push(name.clone());
        }
    }
    inv
}

/// Holds active CoreAudio streams alive; dropping stops playback and capture cleanly.
pub struct CoreAudioSession {
    pub device_label: String,
    pub monitor_label: Option<String>,
    _output_stream: Stream,
    _input_stream: Stream,
    _monitor_stream: Option<Stream>,
}

fn find_device_by_name<I: Iterator<Item = Device>>(
    devices: I,
    preferred: Option<&str>,
) -> Option<(Device, String)> {
    let list: Vec<(Device, String)> = devices
        .filter_map(|d| {
            let name = d.description().ok()?.name().to_string();
            Some((d, name))
        })
        .collect();

    if let Some(pref) = preferred {
        let pref_lc = pref.to_lowercase();
        if let Some(found) = list
            .iter()
            .position(|(_, n)| n.to_lowercase().contains(&pref_lc))
        {
            return Some(list.into_iter().nth(found).unwrap());
        }
    }

    // Default preference: auto-select BlackHole 2ch when present.
    if let Some(found) = list
        .iter()
        .position(|(_, n)| n.to_lowercase().contains("blackhole"))
    {
        return Some(list.into_iter().nth(found).unwrap());
    }

    list.into_iter().next()
}

fn find_monitor_speaker(modem_device_name: &str) -> Option<(Device, String)> {
    let host = cpal::default_host();
    let modem_lc = modem_device_name.to_lowercase();

    // First try the macOS default output device, provided it is not the modem virtual cable itself.
    if let Some(def) = host.default_output_device() {
        if let Ok(desc) = def.description() {
            let name = desc.name().to_string();
            if name.to_lowercase() != modem_lc && !name.to_lowercase().contains("blackhole") {
                return Some((def, name));
            }
        }
    }

    // Fallback: look for built-in speakers / headphones / AirPods.
    if let Ok(outputs) = host.output_devices() {
        for dev in outputs {
            if let Ok(desc) = dev.description() {
                let name = desc.name().to_string();
                let lc = name.to_lowercase();
                if lc != modem_lc
                    && !lc.contains("blackhole")
                    && (lc.contains("speaker")
                        || lc.contains("headphone")
                        || lc.contains("airpod")
                        || lc.contains("macbook")
                        || lc.contains("built-in"))
                {
                    return Some((dev, name));
                }
            }
        }
    }

    None
}

/// Start full-duplex CoreAudio streams on the selected modem device (e.g. `BlackHole 2ch`)
/// plus an optional speaker monitor stream.
pub fn start_coreaudio(
    preferred_device: Option<&str>,
    duplex: DuplexMode,
    params: LiveAudioParams,
) -> Result<(CoreAudioSession, AudioEndpoints), String> {
    let host = cpal::default_host();

    let out_devices = host
        .output_devices()
        .map_err(|e| format!("Failed to enumerate CoreAudio output devices: {}", e))?;
    let (out_dev, out_name) = find_device_by_name(out_devices, preferred_device)
        .ok_or_else(|| "No CoreAudio output device found".to_string())?;

    let in_devices = host
        .input_devices()
        .map_err(|e| format!("Failed to enumerate CoreAudio input devices: {}", e))?;
    // Try matching the same device name for input (crucial for BlackHole 2ch loopback).
    let (in_dev, in_name) = find_device_by_name(in_devices, Some(&out_name))
        .or_else(|| {
            host.default_input_device().and_then(|d| {
                let n = d.description().ok()?.name().to_string();
                Some((d, n))
            })
        })
        .ok_or_else(|| "No CoreAudio input device found".to_string())?;

    let out_default = out_dev
        .default_output_config()
        .map_err(|e| format!("Failed to query output config for '{}': {}", out_name, e))?;
    let in_default = in_dev
        .default_input_config()
        .map_err(|e| format!("Failed to query input config for '{}': {}", in_name, e))?;

    let out_channels = out_default.channels().max(1);
    let in_channels = in_default.channels().max(1);

    let out_config = StreamConfig {
        channels: out_channels,
        sample_rate: SAMPLE_RATE,
        buffer_size: cpal::BufferSize::Default,
    };
    let in_config = StreamConfig {
        channels: in_channels,
        sample_rate: SAMPLE_RATE,
        buffer_size: cpal::BufferSize::Default,
    };

    let (endpoints, mut tx0_c, mut tx1_c, mut mon_extra_c, mut rx0_p, mut rx1_p) =
        allocate_ring_pairs();

    // Optional separate ring buffer feeding the audible monitor speaker stream (stereo interleaved).
    let (mut mon_mix_p, mut mon_mix_c) = HeapRb::<f32>::new(AUDIO_RING_CAPACITY * 2).split();

    let params_out = params.clone();
    let is_fdd = duplex == DuplexMode::FddMono;

    let output_stream = out_dev
        .build_output_stream(
            out_config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                let mon_on = params_out.get_monitor_enabled();
                let mon_vol = params_out.get_monitor_volume();
                let chs = out_channels as usize;

                for frame in data.chunks_exact_mut(chs) {
                    let s0 = tx0_c.try_pop().unwrap_or(0.0);
                    let s1 = tx1_c.try_pop().unwrap_or(0.0);
                    let extra = mon_extra_c.try_pop().unwrap_or(0.0);

                    // Route dial-up handshake / auxiliary audio into the virtual audio device
                    // so recordings of BlackHole 2ch capture the full dial-up sequence too.
                    let line0 = (s0 + extra).clamp(-1.0, 1.0);
                    let line1 = (s1 + extra).clamp(-1.0, 1.0);

                    if is_fdd || chs == 1 {
                        let mono = ((s0 + s1) * 0.5 + extra).clamp(-1.0, 1.0);
                        for sample in frame.iter_mut() {
                            *sample = mono;
                        }
                    } else {
                        frame[0] = line0;
                        frame[1] = line1;
                        for sample in frame.iter_mut().skip(2) {
                            *sample = 0.0;
                        }
                    }

                    if mon_on {
                        // Subtle stereo panning so Node A chirps slightly left and Node B slightly right.
                        let ml = ((line0 * 0.72 + line1 * 0.28) * mon_vol).clamp(-0.95, 0.95);
                        let mr = ((line0 * 0.28 + line1 * 0.72) * mon_vol).clamp(-0.95, 0.95);
                        let _ = mon_mix_p.try_push(ml);
                        let _ = mon_mix_p.try_push(mr);
                    }
                }
            },
            |err| {
                tracing::warn!("CoreAudio output stream error: {}", err);
            },
            None,
        )
        .map_err(|e| {
            format!(
                "Failed to build output stream on '{}' at {} Hz: {}",
                out_name, SAMPLE_RATE, e
            )
        })?;

    let input_stream = in_dev
        .build_input_stream(
            in_config,
            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                let chs = in_channels as usize;
                for frame in data.chunks_exact(chs) {
                    if is_fdd || chs == 1 {
                        let mono = frame[0];
                        let _ = rx0_p.try_push(mono);
                        let _ = rx1_p.try_push(mono);
                    } else {
                        let _ = rx0_p.try_push(frame[0]);
                        let _ = rx1_p.try_push(frame[1]);
                    }
                }
            },
            |err| {
                tracing::warn!("CoreAudio input stream error: {}", err);
            },
            None,
        )
        .map_err(|e| {
            format!(
                "Failed to build input stream on '{}' at {} Hz: {}",
                in_name, SAMPLE_RATE, e
            )
        })?;

    output_stream
        .play()
        .map_err(|e| format!("Failed to start output stream: {}", e))?;
    input_stream
        .play()
        .map_err(|e| format!("Failed to start input stream: {}", e))?;

    // Open optional speaker monitor stream on the Mac's built-in speakers / headphones.
    let (monitor_stream, monitor_label) = if let Some((mon_dev, mon_name)) =
        find_monitor_speaker(&out_name)
    {
        if let Ok(mon_def) = mon_dev.default_output_config() {
            let mon_chs = mon_def.channels().max(1);
            let mon_cfg = StreamConfig {
                channels: mon_chs,
                sample_rate: SAMPLE_RATE,
                buffer_size: cpal::BufferSize::Default,
            };
            match mon_dev.build_output_stream(
                mon_cfg,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    let chs = mon_chs as usize;
                    for frame in data.chunks_exact_mut(chs) {
                        let ml = mon_mix_c.try_pop().unwrap_or(0.0);
                        let mr = mon_mix_c.try_pop().unwrap_or(0.0);
                        if chs == 1 {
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
                |err| {
                    tracing::warn!("Monitor speaker stream error: {}", err);
                },
                None,
            ) {
                Ok(stream) => {
                    if stream.play().is_ok() {
                        (Some(stream), Some(mon_name))
                    } else {
                        (None, None)
                    }
                }
                Err(_) => (None, None),
            }
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    let device_label = if out_name == in_name {
        format!("CoreAudio: {} ({} Hz)", out_name, SAMPLE_RATE)
    } else {
        format!("CoreAudio: OUT={} / IN={} ({} Hz)", out_name, in_name, SAMPLE_RATE)
    };

    let _ = SampleRate::from(SAMPLE_RATE);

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
/// and simulated modem tones remain audible even when not using BlackHole.
pub fn start_monitor_only_stream(
    mut mon_mix_c: ringbuf::HeapCons<f32>,
) -> Option<(Stream, String)> {
    let (mon_dev, mon_name) = find_monitor_speaker("")?;
    let mon_def = mon_dev.default_output_config().ok()?;
    let mon_chs = mon_def.channels().max(1);
    let mon_cfg = StreamConfig {
        channels: mon_chs,
        sample_rate: SAMPLE_RATE,
        buffer_size: cpal::BufferSize::Default,
    };
    let stream = mon_dev
        .build_output_stream(
            mon_cfg,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                let chs = mon_chs as usize;
                for frame in data.chunks_exact_mut(chs) {
                    let ml = mon_mix_c.try_pop().unwrap_or(0.0);
                    let mr = mon_mix_c.try_pop().unwrap_or(0.0);
                    if chs == 1 {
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
        .ok()?;
    stream.play().ok()?;
    Some((stream, mon_name))
}
