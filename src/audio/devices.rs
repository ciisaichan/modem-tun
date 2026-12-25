//! Host audio device discovery, loopback/hardware selection, and stream format negotiation.

use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{Device, SampleFormat, StreamConfig};

use crate::dsp::SAMPLE_RATE;

/// Discovered host audio device names for display in the GUI device selectors.
#[derive(Clone, Debug, Default)]
pub struct AudioDeviceInventory {
    pub input_devices: Vec<String>,
    pub output_devices: Vec<String>,
    /// Devices that appear in both input and output lists (e.g., `BlackHole 2ch`).
    pub duplex_devices: Vec<String>,
}

/// Query available OS audio devices across CoreAudio / WASAPI / ALSA / PipeWire.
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

pub(super) fn is_virtual_loopback_name(name: &str) -> bool {
    let lc = name.to_lowercase();
    lc.contains("blackhole")
        || lc.contains("vb-audio")
        || lc.contains("cable input")
        || lc.contains("cable output")
        || lc.contains("virtual cable")
        || lc.contains("loopback")
        || lc.contains("null")
        || lc.contains("monitor of")
}

pub(super) fn find_output_device(preferred: Option<&str>, is_loopback: bool) -> Option<(Device, String)> {
    let host = cpal::default_host();
    let list: Vec<(Device, String)> = host
        .output_devices()
        .ok()?
        .filter_map(|d| {
            let name = d.description().ok()?.name().to_string();
            Some((d, name))
        })
        .collect();

    if let Some(pref) = preferred {
        let pref_lc = pref.to_lowercase();
        if let Some(idx) = list
            .iter()
            .position(|(_, n)| n.to_lowercase().contains(&pref_lc))
        {
            return Some(list.into_iter().nth(idx).unwrap());
        }
    }

    if is_loopback {
        // Auto-select virtual loopback sink per OS (BlackHole / VB-Cable Input / PipeWire null).
        for needle in ["blackhole", "cable input", "virtual cable", "null", "loopback"] {
            if let Some(idx) = list
                .iter()
                .position(|(_, n)| n.to_lowercase().contains(needle))
            {
                return Some(list.into_iter().nth(idx).unwrap());
            }
        }
    } else if let Some(def) = host.default_output_device() {
        if let Ok(desc) = def.description() {
            return Some((def, desc.name().to_string()));
        }
    }

    list.into_iter().next()
}

pub(super) fn find_input_device(
    preferred: Option<&str>,
    paired_out_name: &str,
    is_loopback: bool,
) -> Option<(Device, String)> {
    let host = cpal::default_host();
    let list: Vec<(Device, String)> = host
        .input_devices()
        .ok()?
        .filter_map(|d| {
            let name = d.description().ok()?.name().to_string();
            Some((d, name))
        })
        .collect();

    if let Some(pref) = preferred {
        let pref_lc = pref.to_lowercase();
        // On Windows VB-Cable, if user passed `--device "CABLE Input"`, map input to `"CABLE Output"`.
        let mapped_pref = if pref_lc.contains("cable input") {
            "cable output".to_string()
        } else {
            pref_lc
        };
        if let Some(idx) = list
            .iter()
            .position(|(_, n)| n.to_lowercase().contains(&mapped_pref))
        {
            return Some(list.into_iter().nth(idx).unwrap());
        }
    }

    if is_loopback {
        let out_lc = paired_out_name.to_lowercase();
        // Exact same virtual loopback name (macOS BlackHole 2ch).
        if let Some(idx) = list.iter().position(|(_, n)| n.to_lowercase() == out_lc) {
            return Some(list.into_iter().nth(idx).unwrap());
        }
        // Windows VB-Cable: output is "CABLE Input", input is "CABLE Output".
        if out_lc.contains("cable input") {
            if let Some(idx) = list
                .iter()
                .position(|(_, n)| n.to_lowercase().contains("cable output"))
            {
                return Some(list.into_iter().nth(idx).unwrap());
            }
        }
        // Linux PipeWire/PulseAudio: monitor source for null sink.
        for needle in ["blackhole", "cable output", "monitor of", "loopback", "null"] {
            if let Some(idx) = list
                .iter()
                .position(|(_, n)| n.to_lowercase().contains(needle))
            {
                return Some(list.into_iter().nth(idx).unwrap());
            }
        }
    }

    if let Some(def) = host.default_input_device() {
        if let Ok(desc) = def.description() {
            return Some((def, desc.name().to_string()));
        }
    }

    list.into_iter().next()
}

pub(super) fn find_monitor_speaker(modem_device_name: &str) -> Option<(Device, String)> {
    let host = cpal::default_host();
    let modem_lc = modem_device_name.to_lowercase();

    if let Some(def) = host.default_output_device() {
        if let Ok(desc) = def.description() {
            let name = desc.name().to_string();
            if name.to_lowercase() != modem_lc && !is_virtual_loopback_name(&name) {
                return Some((def, name));
            }
        }
    }

    if let Ok(outputs) = host.output_devices() {
        for dev in outputs {
            if let Ok(desc) = dev.description() {
                let name = desc.name().to_string();
                let lc = name.to_lowercase();
                if lc != modem_lc
                    && !is_virtual_loopback_name(&name)
                    && (lc.contains("speaker")
                        || lc.contains("headphone")
                        || lc.contains("airpod")
                        || lc.contains("macbook")
                        || lc.contains("built-in")
                        || lc.contains("realtek")
                        || lc.contains("analog")
                        || lc.contains("default"))
                {
                    return Some((dev, name));
                }
            }
        }
    }

    None
}

/// Choose the best `(StreamConfig, SampleFormat)` for a device: prefer `48,000 Hz` `f32`,
/// falling back cleanly to the device's native rate (`44,100 Hz`, `96,000 Hz`, etc.) or `i16`.
pub(super) fn negotiate_output_config(dev: &Device) -> Result<(StreamConfig, SampleFormat), String> {
    let def = dev
        .default_output_config()
        .map_err(|e| format!("Failed to query default output config: {}", e))?;
    let def_ch = def.channels().max(1);
    let def_sr = def.sample_rate();
    let def_fmt = def.sample_format();

    // Check if 48 kHz f32 is natively supported (avoids resampling when possible).
    if let Ok(ranges) = dev.supported_output_configs() {
        for r in ranges {
            if r.channels() == def_ch
                && r.sample_format() == SampleFormat::F32
                && r.min_sample_rate() <= SAMPLE_RATE
                && r.max_sample_rate() >= SAMPLE_RATE
            {
                return Ok((
                    StreamConfig {
                        channels: def_ch,
                        sample_rate: SAMPLE_RATE,
                        buffer_size: cpal::BufferSize::Default,
                    },
                    SampleFormat::F32,
                ));
            }
        }
    }

    let fmt = match def_fmt {
        SampleFormat::F32 | SampleFormat::I16 => def_fmt,
        _ => SampleFormat::F32,
    };
    Ok((
        StreamConfig {
            channels: def_ch,
            sample_rate: def_sr,
            buffer_size: cpal::BufferSize::Default,
        },
        fmt,
    ))
}

pub(super) fn negotiate_input_config(dev: &Device) -> Result<(StreamConfig, SampleFormat), String> {
    let def = dev
        .default_input_config()
        .map_err(|e| format!("Failed to query default input config: {}", e))?;
    let def_ch = def.channels().max(1);
    let def_sr = def.sample_rate();
    let def_fmt = def.sample_format();

    if let Ok(ranges) = dev.supported_input_configs() {
        for r in ranges {
            if r.channels() == def_ch
                && r.sample_format() == SampleFormat::F32
                && r.min_sample_rate() <= SAMPLE_RATE
                && r.max_sample_rate() >= SAMPLE_RATE
            {
                return Ok((
                    StreamConfig {
                        channels: def_ch,
                        sample_rate: SAMPLE_RATE,
                        buffer_size: cpal::BufferSize::Default,
                    },
                    SampleFormat::F32,
                ));
            }
        }
    }

    let fmt = match def_fmt {
        SampleFormat::F32 | SampleFormat::I16 => def_fmt,
        _ => SampleFormat::F32,
    };
    Ok((
        StreamConfig {
            channels: def_ch,
            sample_rate: def_sr,
            buffer_size: cpal::BufferSize::Default,
        },
        fmt,
    ))
}
