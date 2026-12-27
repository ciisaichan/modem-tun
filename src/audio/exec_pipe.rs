//! Pure-Rust external audio subprocess pipe transport (`--audio-exec <cmd>`).
//!
//! Spawns a user-configured external audio helper with raw 48 kHz signed 16-bit little-endian
//! PCM bridged over standard `stdin` (modem TX -> child) and `stdout` (child -> modem RX),
//! allowing clean decoupling from external SIP/VoIP tools, `ffmpeg`, SDR pipelines, or test scripts
//! with zero extra crate dependencies.

use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::HeapRb;

use crate::audio::wav_recorder::WavTap;
use crate::audio::{
    allocate_ring_pairs, AudioEndpoints, DcBlocker, LiveAudioParams, RxOverrunTracker, SoftAgc,
    TxUnderrunDetector,
};
use crate::config::DuplexMode;
use crate::dsp::aec::{AcousticEchoCanceller, AecConfig, AecControl};
use crate::dsp::SAMPLE_RATE;

/// Frames per 5 ms I/O block at 48 kHz.
const BLOCK_FRAMES: usize = 240;

/// Split a command-line string into executable + arguments, supporting single and double quotes.
pub fn split_command_line(input: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                current.push(c);
            }
        } else if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                if let Some(&next) = chars.peek() {
                    if next == '"' || next == '\\' {
                        current.push(chars.next().unwrap());
                    } else {
                        current.push('\\');
                    }
                } else {
                    current.push('\\');
                }
            } else {
                current.push(c);
            }
        } else {
            match c {
                '\'' => {
                    in_single = true;
                    in_token = true;
                }
                '"' => {
                    in_double = true;
                    in_token = true;
                }
                '\\' => {
                    in_token = true;
                    if let Some(&next) = chars.peek() {
                        if next.is_whitespace() || next == '"' || next == '\'' || next == '\\' {
                            current.push(chars.next().unwrap());
                        } else {
                            // Preserve Windows-style path backslashes (e.g. `C:\bin\helper.exe`).
                            current.push('\\');
                        }
                    } else {
                        current.push('\\');
                    }
                }
                ch if ch.is_whitespace() => {
                    if in_token {
                        args.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                ch => {
                    current.push(ch);
                    in_token = true;
                }
            }
        }
    }

    if in_single || in_double {
        return Err("Unclosed quote in external audio command line".to_string());
    }
    if in_token {
        args.push(current);
    }
    if args.is_empty() {
        return Err("External audio command line is empty".to_string());
    }
    Ok(args)
}

/// Active external audio subprocess pipe session; dropping kills/reaps the child cleanly.
pub struct ExecPipeSession {
    pub device_label: String,
    stop: Arc<AtomicBool>,
    child: Option<Child>,
    workers: Vec<JoinHandle<()>>,
}

impl Drop for ExecPipeSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Start an external audio helper subprocess streaming 48 kHz `s16le` PCM over stdin/stdout.
pub fn start_exec_pipe(
    command_line: &str,
    duplex: DuplexMode,
    is_loopback: bool,
    params: LiveAudioParams,
    wav_tap: Option<WavTap>,
) -> Result<(ExecPipeSession, AudioEndpoints), String> {
    let parts = split_command_line(command_line)?;
    let is_mono = duplex.is_mono();
    let channels: usize = if is_mono { 1 } else { 2 };

    let mut cmd = Command::new(&parts[0]);
    if parts.len() > 1 {
        cmd.args(&parts[1..]);
    }
    cmd.env("MODEM_TUN_RATE", SAMPLE_RATE.to_string())
        .env("MODEM_TUN_CHANNELS", channels.to_string())
        .env("MODEM_TUN_FORMAT", "s16le")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn external audio helper '{}': {}", parts[0], e))?;
    let mut child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| "Failed to attach stdin pipe to external audio helper".to_string())?;
    let mut child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Failed to attach stdout pipe to external audio helper".to_string())?;

    let (mut endpoints, mut tx0_c, mut tx1_c, mut rx0_p, mut rx1_p) = allocate_ring_pairs();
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

    let stop = Arc::new(AtomicBool::new(false));
    let block_bytes = BLOCK_FRAMES * channels * 2;

    // Thread 1: 5 ms paced TX pipe writer (modem TX -> child stdin).
    let stop_tx = stop.clone();
    let params_tx = params.clone();
    let tx_thread = thread::Builder::new()
        .name("exec-pipe-tx".to_string())
        .spawn(move || {
            let mut tx_det0 = TxUnderrunDetector::default();
            let mut tx_det1 = TxUnderrunDetector::default();
            let mut out_bytes = vec![0u8; block_bytes];
            let block_dur = Duration::from_micros(5_000);
            let mut next_tick = Instant::now();

            while !stop_tx.load(Ordering::Relaxed) {
                let now = Instant::now();
                if now < next_tick {
                    thread::sleep(next_tick - now);
                }
                next_tick += block_dur;
                if next_tick + Duration::from_millis(120) < Instant::now() {
                    next_tick = Instant::now();
                }

                for i in 0..BLOCK_FRAMES {
                    let s0 = tx_det0.on_pop(tx0_c.try_pop(), &params_tx).clamp(-1.0, 1.0);
                    let s1 = tx_det1.on_pop(tx1_c.try_pop(), &params_tx).clamp(-1.0, 1.0);
                    if use_aec {
                        let _ = aec_ref0_p.try_push(s0);
                        let _ = aec_ref1_p.try_push(s1);
                    }
                    if let Some(ref mut p) = tap_tx0_p {
                        let _ = p.try_push(s0);
                    }
                    if let Some(ref mut p) = tap_tx1_p {
                        let _ = p.try_push(s1);
                    }

                    if is_mono {
                        let m = if is_loopback {
                            ((s0 + s1) * 0.5).clamp(-1.0, 1.0)
                        } else {
                            (s0 + s1).clamp(-1.0, 1.0)
                        };
                        let mi = (m * i16::MAX as f32).round() as i16;
                        out_bytes[i * 2..i * 2 + 2].copy_from_slice(&mi.to_le_bytes());
                    } else {
                        let i0 = (s0 * i16::MAX as f32).round() as i16;
                        let i1 = (s1 * i16::MAX as f32).round() as i16;
                        let base = i * 4;
                        out_bytes[base..base + 2].copy_from_slice(&i0.to_le_bytes());
                        out_bytes[base + 2..base + 4].copy_from_slice(&i1.to_le_bytes());
                    }
                }

                if child_stdin.write_all(&out_bytes).is_err() || child_stdin.flush().is_err() {
                    break;
                }
            }
        })
        .map_err(|e| format!("Failed to spawn exec-pipe TX thread: {}", e))?;

    // Thread 2: RX pipe reader (child stdout -> modem RX rings).
    let stop_rx = stop.clone();
    let params_rx = params;
    let rx_thread = thread::Builder::new()
        .name("exec-pipe-rx".to_string())
        .spawn(move || {
            let mut in_bytes = vec![0u8; block_bytes];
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
            let mut aec_pub_tick: u32 = 0;
            let inv_i16 = 1.0f32 / (i16::MAX as f32);
            let mut tap_ch0 = [0.0f32; BLOCK_FRAMES];
            let mut tap_ch1 = [0.0f32; BLOCK_FRAMES];

            while !stop_rx.load(Ordering::Relaxed) {
                if child_stdout.read_exact(&mut in_bytes).is_err() {
                    break;
                }

                if let (Some(ctrl), Some(dsp)) = (&aec_caller_ctrl, &mut aec_caller) {
                    match ctrl.take_cmd() {
                        AecControl::CMD_BEGIN_CAL => {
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

                let rx_gain = params_rx.get_rx_gain();
                let rx_agc = params_rx.get_rx_agc();
                let mut last_rms0 = 0.0f32;
                let mut last_rms1 = 0.0f32;

                for i in 0..BLOCK_FRAMES {
                    let (raw0, raw1) = if is_mono {
                        let s = i16::from_le_bytes([in_bytes[i * 2], in_bytes[i * 2 + 1]]);
                        let f = (s as f32 * inv_i16).clamp(-1.0, 1.0);
                        (f, f)
                    } else {
                        let base = i * 4;
                        let s0 = i16::from_le_bytes([in_bytes[base], in_bytes[base + 1]]);
                        let s1 = i16::from_le_bytes([in_bytes[base + 2], in_bytes[base + 3]]);
                        (
                            (s0 as f32 * inv_i16).clamp(-1.0, 1.0),
                            (s1 as f32 * inv_i16).clamp(-1.0, 1.0),
                        )
                    };

                    let r0 = dc_rx0.process(raw0);
                    let r1 = if is_mono { r0 } else { dc_rx1.process(raw1) };

                    let (pre0, pre1) = if use_aec {
                        while aec_ref0_c.occupied_len() > 4_096 {
                            let _ = aec_ref0_c.try_pop();
                        }
                        while aec_ref1_c.occupied_len() > 4_096 {
                            let _ = aec_ref1_c.try_pop();
                        }
                        let ref0 = aec_ref0_c.try_pop().unwrap_or(0.0);
                        let ref1 = aec_ref1_c.try_pop().unwrap_or(0.0);
                        let c_ans = aec_answerer
                            .as_mut()
                            .map(|d| d.process_sample(ref1, r0))
                            .unwrap_or(r0);
                        let c_cal = aec_caller
                            .as_mut()
                            .map(|d| d.process_sample(ref0, r1))
                            .unwrap_or(r1);
                        (c_ans, c_cal)
                    } else {
                        (r0, r1)
                    };

                    let (out0, rms0) = agc0.process(pre0, rx_gain, rx_agc);
                    let (out1, rms1) = if is_mono && !use_aec {
                        (out0, rms0)
                    } else {
                        agc1.process(pre1, rx_gain, rx_agc)
                    };
                    last_rms0 = rms0;
                    last_rms1 = rms1;

                    ov0.push(&mut rx0_p, out0, &params_rx);
                    ov1.push(&mut rx1_p, out1, &params_rx);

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
                        if is_loopback && !is_mono {
                            tap_ch0[i] = r0;
                            tap_ch1[i] = r1;
                        } else if !is_mono {
                            tap_ch0[i] = (t0 + r0).clamp(-1.0, 1.0);
                            tap_ch1[i] = (t1 + r1).clamp(-1.0, 1.0);
                        } else {
                            let local_tx = if is_loopback {
                                ((t0 + t1) * 0.5).clamp(-1.0, 1.0)
                            } else {
                                (t0 + t1).clamp(-1.0, 1.0)
                            };
                            tap_ch0[i] = local_tx;
                            tap_ch1[i] = r0;
                        }
                    }
                }

                params_rx.set_rx_rms(0, last_rms0);
                params_rx.set_rx_rms(1, last_rms1);
                if let Some(ref tap) = wav_tap {
                    tap.push_stereo(&tap_ch0, &tap_ch1);
                }

                if use_aec {
                    aec_pub_tick = aec_pub_tick.wrapping_add(1);
                    if aec_pub_tick.is_multiple_of(20) {
                        let export_ir = aec_pub_tick.is_multiple_of(60)
                            && params_rx.get_aec_ir_preview_requested();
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
        .map_err(|e| format!("Failed to spawn exec-pipe RX thread: {}", e))?;

    let device_label = format!(
        "Exec Pipe: {} ({} Hz {}ch s16le)",
        parts[0], SAMPLE_RATE, channels
    );

    Ok((
        ExecPipeSession {
            device_label,
            stop,
            child: Some(child),
            workers: vec![tx_thread, rx_thread],
        },
        endpoints,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_command_line_handles_quotes_and_errors() {
        assert_eq!(
            split_command_line("ffmpeg -f s16le -ar 48000 -i pipe:0").unwrap(),
            vec!["ffmpeg", "-f", "s16le", "-ar", "48000", "-i", "pipe:0"]
        );
        assert_eq!(
            split_command_line(r#""/path/with spaces/helper" --arg 'hello world' --tag "a\"b""#)
                .unwrap(),
            vec!["/path/with spaces/helper", "--arg", "hello world", "--tag", r#"a"b"#]
        );
        assert_eq!(
            split_command_line(r"C:\Tools\audio_helper.exe --rate 48000").unwrap(),
            vec![r"C:\Tools\audio_helper.exe", "--rate", "48000"]
        );
        assert!(split_command_line("   ").is_err());
        assert!(split_command_line("helper \"unclosed").is_err());
        assert!(split_command_line("helper 'unclosed").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn exec_pipe_cat_loopback_transfers_stereo_and_mono_audio() {
        if !std::path::Path::new("/bin/cat").exists() {
            return;
        }

        // 1. Stereo loopback via `/bin/cat`: ch0 (1000 Hz) and ch1 (2100 Hz) stay isolated.
        {
            let params = LiveAudioParams::new(false, 0.0, 55.0, false);
            let (sess, mut eps) = start_exec_pipe(
                "/bin/cat",
                DuplexMode::StereoSplit,
                true,
                params,
                None,
            )
            .expect("start_exec_pipe /bin/cat stereo");
            assert!(sess.device_label.contains("2ch"));

            let n = 4_800usize; // 100 ms
            for i in 0..n {
                let s0 =
                    0.6 * (std::f32::consts::TAU * 1_000.0 * i as f32 / SAMPLE_RATE as f32).sin();
                let s1 =
                    0.6 * (std::f32::consts::TAU * 2_100.0 * i as f32 / SAMPLE_RATE as f32).sin();
                let _ = eps.tx_ch0.try_push(s0);
                let _ = eps.tx_ch1.try_push(s1);
            }

            let mut rx0 = Vec::with_capacity(n);
            let mut rx1 = Vec::with_capacity(n);
            let deadline = Instant::now() + Duration::from_millis(600);
            while (rx0.len() < n || rx1.len() < n) && Instant::now() < deadline {
                while let Some(s) = eps.rx_ch0.try_pop() {
                    rx0.push(s);
                }
                while let Some(s) = eps.rx_ch1.try_pop() {
                    rx1.push(s);
                }
                thread::sleep(Duration::from_millis(5));
            }
            assert!(rx0.len() >= 3_600 && rx1.len() >= 3_600);

            let rms0 = (rx0[1_000..3_600].iter().map(|v| v * v).sum::<f32>() / 2_600.0).sqrt();
            let rms1 = (rx1[1_000..3_600].iter().map(|v| v * v).sum::<f32>() / 2_600.0).sqrt();
            assert!(
                rms0 > 0.35 && rms1 > 0.35,
                "Expected strong stereo loopback signal (rms0={:.3}, rms1={:.3})",
                rms0,
                rms1
            );
            drop(sess);
        }

        // 2. Mono pipe via `/bin/cat`.
        {
            let params = LiveAudioParams::new(false, 0.0, 55.0, false);
            let (sess, mut eps) = start_exec_pipe(
                "/bin/cat",
                DuplexMode::HalfDuplexMono,
                false,
                params,
                None,
            )
            .expect("start_exec_pipe /bin/cat mono");
            assert!(sess.device_label.contains("1ch"));

            for i in 0..3_600 {
                let s =
                    0.5 * (std::f32::consts::TAU * 1_200.0 * i as f32 / SAMPLE_RATE as f32).sin();
                let _ = eps.tx_ch0.try_push(s);
            }
            let mut rx = Vec::with_capacity(3_600);
            let deadline = Instant::now() + Duration::from_millis(500);
            while rx.len() < 3_000 && Instant::now() < deadline {
                while let Some(s) = eps.rx_ch1.try_pop() {
                    rx.push(s);
                }
                thread::sleep(Duration::from_millis(5));
            }
            assert!(rx.len() >= 2_400);
            let rms = (rx[500..2_400].iter().map(|v| v * v).sum::<f32>() / 1_900.0).sqrt();
            assert!(rms > 0.28, "Expected strong mono loopback signal, got {:.3}", rms);
            drop(sess);
        }
    }
}
