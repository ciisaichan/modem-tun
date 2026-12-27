//! Production-grade Headless CLI runtime, audio device listing, cross-platform
//! graceful shutdown signal handling (`SIGINT`/`SIGTERM` on Unix, `SetConsoleCtrlHandler`
//! on Windows), rich periodic telemetry, and interactive stdin AT/control console.

use std::fmt::Write as _;
use std::io::{BufRead, Write as _};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, TryRecvError};

use crate::at::{preset_short_code, AtProcessor};
use crate::audio::devices::{list_audio_devices, AudioDeviceInventory};
use crate::config::{DuplexMode, ModemPreset, NodeRole};
use crate::engine::ModemEngine;
use crate::telemetry::{LinkState, NodeTelemetry, TelemetrySnapshot};

/// Global shutdown flag flipped by OS signal / console control handlers.
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

const HEADLESS_HELP_TEXT: &str = "\
Headless console commands:
  status        Print current link state, bitrate, TUN, SNR, EVM, V.42 & AEC telemetry
  test          Queue a single built-in test packet (requires ONLINE link)
  burst         Queue a 4-packet test burst (requires ONLINE link)
  redial | dial Hang up (if active) and dial / reconnect
  hangup        Hang up and release TUN/audio (keeps console open)
  devices       Refresh and print available host audio devices
  AT...         Execute any Hayes / V.250 AT command (e.g. AT, ATI6, AT&V, AT+MS=VX2, AT+SRA=1)
  help | ?      Show this command reference
  quit | exit   Hang up cleanly and exit";

/// Outcome of processing one line entered on headless stdin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadlessCmdOutcome {
    /// No output needed (e.g. blank line or quiet AT mode).
    Continue,
    /// Print text response to stdout.
    Print(String),
    /// User requested graceful exit.
    Quit,
}

#[cfg(unix)]
extern "C" fn handle_unix_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn install_signal_handler() {
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    unsafe {
        let handler = handle_unix_signal as *const () as libc::sighandler_t;
        let _ = libc::signal(libc::SIGINT, handler);
        let _ = libc::signal(libc::SIGTERM, handler);
    }
}

#[cfg(target_os = "windows")]
const CTRL_C_EVENT: u32 = 0;
#[cfg(target_os = "windows")]
const CTRL_BREAK_EVENT: u32 = 1;
#[cfg(target_os = "windows")]
const CTRL_CLOSE_EVENT: u32 = 2;

#[cfg(target_os = "windows")]
type HandlerRoutine = unsafe extern "system" fn(u32) -> i32;

#[cfg(target_os = "windows")]
#[link(name = "kernel32")]
extern "system" {
    fn SetConsoleCtrlHandler(handler: Option<HandlerRoutine>, add: i32) -> i32;
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn handle_windows_ctrl(ctrl_type: u32) -> i32 {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT => {
            SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
            1
        }
        _ => 0,
    }
}

#[cfg(target_os = "windows")]
fn install_signal_handler() {
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(handle_windows_ctrl), 1);
    }
}

#[cfg(not(any(unix, target_os = "windows")))]
fn install_signal_handler() {
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
}

fn is_virtual_cable_name(name: &str) -> bool {
    let lc = name.to_ascii_lowercase();
    const NEEDLES: [&str; 13] = [
        "blackhole",
        "vb-audio",
        "vb-cable",
        "cable input",
        "cable output",
        "modem_cable",
        "soundflower",
        "loopback",
        "virtual cable",
        "monitor of",
        "null-sink",
        "null sink",
        "virtual_sink",
    ];
    NEEDLES.iter().any(|n| lc.contains(n))
}

fn recommend_virtual_loopback(inv: &AudioDeviceInventory) -> Option<(String, String)> {
    const OUT_NEEDLES: [&str; 10] = [
        "blackhole",
        "cable input",
        "vb-cable",
        "virtual cable",
        "modem_cable",
        "null-sink",
        "null sink",
        "virtual_sink",
        "soundflower",
        "loopback",
    ];
    const IN_NEEDLES: [&str; 11] = [
        "blackhole",
        "cable output",
        "vb-cable",
        "virtual cable",
        "monitor of",
        "modem_cable",
        "null-sink",
        "null sink",
        "virtual_sink",
        "soundflower",
        "loopback",
    ];

    let out_name = OUT_NEEDLES.iter().find_map(|needle| {
        inv.output_devices
            .iter()
            .find(|n| n.to_ascii_lowercase().contains(needle))
            .cloned()
    })?;

    let out_lc = out_name.to_ascii_lowercase();

    // 1. Exact same name in input list (e.g., BlackHole 2ch).
    if let Some(inp) = inv
        .input_devices
        .iter()
        .find(|n| n.to_ascii_lowercase() == out_lc)
    {
        return Some((out_name, inp.clone()));
    }

    // 2. Windows VB-Cable pair: CABLE Input -> CABLE Output.
    if out_lc.contains("cable input") {
        if let Some(inp) = inv
            .input_devices
            .iter()
            .find(|n| n.to_ascii_lowercase().contains("cable output"))
        {
            return Some((out_name, inp.clone()));
        }
    }

    // 3. Linux PipeWire/PulseAudio monitor source matching sink name.
    if let Some(inp) = inv.input_devices.iter().find(|n| {
        let lc = n.to_ascii_lowercase();
        lc.contains("monitor of") && lc.contains(&out_lc)
    }) {
        return Some((out_name, inp.clone()));
    }

    // 4. Generic virtual loopback input fallback.
    let in_name = IN_NEEDLES.iter().find_map(|needle| {
        inv.input_devices
            .iter()
            .find(|n| n.to_ascii_lowercase().contains(needle))
            .cloned()
    })?;

    Some((out_name, in_name))
}

/// Format host audio devices into a clean table/list suitable for `--list-devices` or `devices`.
pub fn format_audio_devices(inv: &AudioDeviceInventory) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "=== modem-tun Audio Devices ===");
    let _ = writeln!(out);

    let _ = writeln!(out, "Output Devices (TX / Speaker) [{}]:", inv.output_devices.len());
    if inv.output_devices.is_empty() {
        let _ = writeln!(out, "  (none detected)");
    } else {
        for (idx, name) in inv.output_devices.iter().enumerate() {
            let tag = if is_virtual_cable_name(name) {
                "  [virtual loopback]"
            } else {
                ""
            };
            let _ = writeln!(out, "  {:>2}. {}{}", idx + 1, name, tag);
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "Input Devices (RX / Microphone) [{}]:", inv.input_devices.len());
    if inv.input_devices.is_empty() {
        let _ = writeln!(out, "  (none detected)");
    } else {
        for (idx, name) in inv.input_devices.iter().enumerate() {
            let tag = if is_virtual_cable_name(name) {
                "  [virtual loopback]"
            } else {
                ""
            };
            let _ = writeln!(out, "  {:>2}. {}{}", idx + 1, name, tag);
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "Duplex Devices (TX + RX) [{}]:", inv.duplex_devices.len());
    if inv.duplex_devices.is_empty() {
        let _ = writeln!(out, "  (none)");
    } else {
        for (idx, name) in inv.duplex_devices.iter().enumerate() {
            let tag = if is_virtual_cable_name(name) {
                "  [recommended loopback]"
            } else {
                ""
            };
            let _ = writeln!(out, "  {:>2}. {}{}", idx + 1, name, tag);
        }
    }

    let _ = writeln!(out);
    if let Some((tx, rx)) = recommend_virtual_loopback(inv) {
        let _ = writeln!(out, "Recommended Virtual Loopback Pair:");
        let _ = writeln!(out, "  TX (--output-device): {}", tx);
        let _ = writeln!(out, "  RX (--input-device) : {}", rx);
        let _ = writeln!(out, "Example:");
        let _ = writeln!(
            out,
            "  modem-tun loopback --headless --preset vx2 --output-device \"{}\" --input-device \"{}\"",
            tx, rx
        );
    } else {
        let _ = writeln!(out, "No virtual audio loopback cable detected.");
        let _ = writeln!(out, "Tips:");
        let _ = writeln!(
            out,
            "  - Test immediately without hardware: modem-tun --headless --preset vx2 --virtual-wire --no-tun"
        );
        let _ = writeln!(
            out,
            "    (In Loopback mode without explicit device flags, Virtual Wire is auto-enabled.)"
        );
        let _ = writeln!(out, "  - For real OS audio loopback, install a virtual cable:");
        let _ = writeln!(out, "      macOS  : brew install blackhole-2ch");
        let _ = writeln!(
            out,
            "      Windows: VB-Audio Virtual Cable (https://vb-audio.com/Cable/)"
        );
        let _ = writeln!(
            out,
            "      Linux  : pactl load-module module-null-sink sink_name=modem_cable channels=2 rate=48000"
        );
    }

    out
}

/// Enumerate host audio devices to stdout (`modem-tun --list-devices`).
pub fn print_audio_devices() {
    let inv = list_audio_devices();
    print!("{}", format_audio_devices(&inv));
    let _ = std::io::stdout().flush();
}

/// Build the startup configuration banner printed when `--headless` launches.
pub fn format_startup_banner(engine: &ModemEngine) -> String {
    let cfg = &engine.config;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "=== modem-tun v{} [HEADLESS MODE] ===",
        env!("CARGO_PKG_VERSION")
    );

    if cfg.is_loopback {
        let _ = writeln!(out, "Topology  : Loopback (Node A Caller <-> Node B Answerer)");
    } else {
        let _ = writeln!(out, "Topology  : Node ({})", cfg.node_role.label());
    }

    let _ = writeln!(
        out,
        "Modem     : {} | {} | Handshake: {}",
        cfg.preset.label(),
        cfg.duplex.label(),
        cfg.handshake_style.label()
    );

    if let (Some(ref bind), Some(ref peer)) = (&cfg.audio_udp_bind, &cfg.audio_udp_peer) {
        let _ = writeln!(
            out,
            "Audio     : UDP PCM (bind={}, peer={}, codec={})",
            bind,
            peer,
            if cfg.udp_g711 {
                "G.711 mu-law 8kHz"
            } else {
                "PCM s16le 48kHz"
            }
        );
    } else if let Some(ref cmd) = cfg.audio_exec {
        let _ = writeln!(out, "Audio     : Exec Pipe (cmd=\"{}\")", cmd);
    } else if cfg.virtual_wire {
        let echo_str = if cfg.room_echo_enabled {
            format!("ON ({:.0}ms)", cfg.room_echo_delay_ms)
        } else {
            "OFF".to_string()
        };
        let vw_tag = if cfg.voip_g711 {
            "Virtual Wire [G.711]"
        } else {
            "Virtual Wire"
        };
        let _ = writeln!(
            out,
            "Audio     : {} (SNR={:.1}dB, PSTN={}, G.711={}, RoomEcho={}, Monitor={})",
            vw_tag,
            cfg.snr_db,
            if cfg.pstn_filter { "ON" } else { "OFF" },
            if cfg.voip_g711 { "ON" } else { "OFF" },
            echo_str,
            if cfg.monitor_enabled { "ON" } else { "OFF" }
        );
    } else {
        let tx = cfg.preferred_output_device.as_deref().unwrap_or("auto");
        let rx = cfg.preferred_input_device.as_deref().unwrap_or("auto");
        let _ = writeln!(
            out,
            "Audio     : CoreAudio / Host Audio (TX={}, RX={}, Gain={:.2}x, AGC={}, Monitor={})",
            tx,
            rx,
            cfg.rx_gain,
            if cfg.rx_agc { "ON" } else { "OFF" },
            if cfg.monitor_enabled { "ON" } else { "OFF" }
        );
    }

    if let Some(ref wav_path) = cfg.record_wav {
        let _ = writeln!(out, "WAV Rec   : {} (48kHz 16-bit stereo)", wav_path.display());
    }

    if let Some(bridge_desc) = engine.at_bridge_summary() {
        let _ = writeln!(out, "AT Bridge : {}", bridge_desc);
    } else if cfg.at_tcp.is_some() || cfg.pty_path.is_some() {
        let mut parts = Vec::new();
        if let Some(ref addr) = cfg.at_tcp {
            parts.push(format!("TCP={}", addr));
        }
        if let Some(ref pty) = cfg.pty_path {
            parts.push(format!("PTY={}", pty.display()));
        }
        let _ = writeln!(out, "AT Bridge : {}", parts.join(", "));
    }

    if let Some(ref notice) = engine.auto_virtual_wire_notice {
        let _ = writeln!(out, "Notice    : {}", notice);
    } else if cfg.is_loopback && !cfg.virtual_wire && !engine.has_virtual_loopback_cable() {
        let _ = writeln!(
            out,
            "Notice    : No virtual audio loopback cable detected; pass --virtual-wire if host loopback fails."
        );
    }

    if cfg.no_tun {
        let _ = writeln!(
            out,
            "TUN / Net : Dry-Run (--no-tun; no TUN interfaces created)"
        );
    } else if cfg.is_loopback {
        let _ = writeln!(
            out,
            "TUN / Net : Node A {} -> {} | Node B {} -> {} | MTU {} | McastFilter={}",
            cfg.local_ip,
            cfg.peer_ip,
            cfg.node_b_local_ip,
            cfg.node_b_peer_ip,
            cfg.mtu,
            if cfg.filter_multicast { "ON" } else { "OFF" }
        );
    } else {
        let _ = writeln!(
            out,
            "TUN / Net : {} -> {} | MTU {} | McastFilter={}",
            cfg.local_ip,
            cfg.peer_ip,
            cfg.mtu,
            if cfg.filter_multicast { "ON" } else { "OFF" }
        );
    }

    let _ = writeln!(
        out,
        "Link      : V.42={} | V.42bis={} | SRA={} | Region={} | Dial{}#={} (S8={}s, S10={}ds, S11={}ms, S7={}s)",
        if cfg.v42_enabled { "ON" } else { "OFF" },
        if cfg.v42_enabled && cfg.v42bis_enabled {
            "ON"
        } else {
            "OFF"
        },
        if cfg.sra_enabled { "ON" } else { "OFF" },
        cfg.region.label(),
        if cfg.pulse_dial { "(P)" } else { "" },
        cfg.dial_number,
        cfg.s8_pause_secs,
        cfg.carrier_loss_ds,
        cfg.dtmf_duration_ms,
        cfg.carrier_wait_secs
    );

    let stats_str = if cfg.stats_interval_secs > 0 {
        format!("every {}s", cfg.stats_interval_secs)
    } else {
        "off".to_string()
    };
    let _ = writeln!(
        out,
        "Runtime   : Stats={} | Auto-Redial={} | Stdin={}",
        stats_str,
        if cfg.auto_redial { "ON" } else { "OFF" },
        if cfg.headless_stdin {
            "interactive"
        } else {
            "disabled"
        }
    );

    if !cfg.no_tun {
        let ping_cmd = if cfg!(target_os = "windows") {
            format!("ping -n 5 {}", cfg.peer_ip)
        } else {
            format!("ping -c 5 {}", cfg.peer_ip)
        };
        let _ = writeln!(out, "Test IP   : {}", ping_cmd);
        if cfg.is_loopback {
            let _ = writeln!(
                out,
                "HTTP Test : python3 -m http.server --bind {} 8080  &&  curl http://{}:8080/",
                cfg.node_b_local_ip, cfg.peer_ip
            );
        }
    } else {
        let _ = writeln!(
            out,
            "DSP Test  : Type 'test' or 'burst' once ONLINE to send test packets."
        );
    }

    if cfg.headless_stdin {
        let _ = writeln!(
            out,
            "Console   : status | test | burst | redial | hangup | devices | AT... (ATI6, AT&V) | help | quit"
        );
    }
    let _ = writeln!(
        out,
        "Shutdown  : Press Ctrl+C (or send SIGTERM) to hang up and release TUN/audio cleanly."
    );
    out
}

fn format_bps(bps: f32) -> String {
    if bps >= 1000.0 {
        format!("{:.1}k", bps / 1000.0)
    } else {
        format!("{:.0}", bps)
    }
}

fn format_rx_dbfs(rms: f32) -> String {
    if rms > 1e-4 {
        let db = (20.0 * rms.log10()).clamp(-48.0, 0.0);
        format!("{:.1}dBFS", db)
    } else {
        "---dBFS".to_string()
    }
}

fn format_node_metrics(
    label: &str,
    node: &NodeTelemetry,
    rx_rms: f32,
    v42_active: bool,
    v42bis_active: bool,
    show_aec: bool,
    vw_snr_db: Option<f32>,
) -> String {
    let snr_str = node
        .measured_snr_db
        .map(|s| format!("{:.1}dB", s))
        .or_else(|| vw_snr_db.map(|s| format!("{:.0}dB", s)))
        .unwrap_or_else(|| "N/A".to_string());

    let mut s = format!(
        "{}(tx={}/{}bps rx={}/{}bps crc={} evm={:.1}% snr={} rx_lvl={}",
        label,
        node.tx_packets,
        format_bps(node.tx_bps),
        node.rx_packets,
        format_bps(node.rx_bps),
        node.crc_errors,
        node.evm_rms_percent,
        snr_str,
        format_rx_dbfs(rx_rms),
    );

    if v42_active || node.v42_retransmits > 0 {
        let _ = write!(s, " retx={}", node.v42_retransmits);
        if v42bis_active {
            let comp_pct = if node.v42_raw_bytes > 0 {
                ((1.0 - (node.v42_wire_bytes as f32 / node.v42_raw_bytes as f32)) * 100.0)
                    .clamp(0.0, 99.9)
            } else {
                0.0
            };
            let _ = write!(s, " comp={:.0}%", comp_pct);
        }
    }

    if show_aec || node.aec_erle_db > 0.1 {
        let _ = write!(s, " aec={:.1}dB", node.aec_erle_db);
    }

    s.push(')');
    s
}

/// Format a rich single-line status summary from an already-captured [`TelemetrySnapshot`].
pub fn format_status_from_snapshot(engine: &ModemEngine, snap: &TelemetrySnapshot) -> String {
    let state_str = if matches!(
        snap.link_state,
        LinkState::Handshaking | LinkState::WaitingForCall
    ) && !snap.handshake_stage.is_empty()
    {
        format!("{} ({})", snap.link_state.label(), snap.handshake_stage)
    } else {
        snap.link_state.label().to_string()
    };

    let profile_str = match engine.config.preset {
        ModemPreset::Vx2HyperOfdm => snap
            .negotiated_vx2_profile
            .map(|p| p.label())
            .unwrap_or_else(|| "VX2".to_string()),
        ModemPreset::Vx1HyperBand => snap
            .negotiated_vx1_tier
            .map(|t| t.label().to_string())
            .unwrap_or_else(|| "VX1".to_string()),
        p => format!("{} {}bps", preset_short_code(p), p.bitrate_bps()),
    };

    let tun_str = if let Some(ref nb) = snap.node_b {
        if snap.node_a.interface_name == "dry-run" && nb.interface_name == "dry-run" {
            "dry-run".to_string()
        } else {
            format!("{}/{}", snap.node_a.interface_name, nb.interface_name)
        }
    } else {
        snap.node_a.interface_name.clone()
    };

    let v42_active = snap.v42_active;
    let v42bis_active = snap.v42bis_active;
    let show_aec = engine.config.duplex == DuplexMode::AecFullDuplexMono;
    let vw_snr = engine
        .config
        .virtual_wire
        .then(|| engine.audio_params.get_snr_db());

    let xrun_tx = snap
        .tx_underruns
        .max(engine.audio_params.get_tx_underruns());
    let xrun_rx = snap
        .rx_overruns
        .max(engine.audio_params.get_rx_overruns());
    let xrun_suffix = if xrun_tx > 0 || xrun_rx > 0 {
        format!(" | xrun={}/{}", xrun_tx, xrun_rx)
    } else {
        String::new()
    };

    if let Some(ref nb) = snap.node_b {
        let a_str = format_node_metrics(
            "A",
            &snap.node_a,
            engine.audio_params.get_rx_rms(1),
            v42_active,
            v42bis_active,
            show_aec,
            vw_snr,
        );
        let b_str = format_node_metrics(
            "B",
            nb,
            engine.audio_params.get_rx_rms(0),
            v42_active,
            v42bis_active,
            show_aec,
            vw_snr,
        );
        format!(
            "STATE={} | {} | tun={} | {} | {}{}",
            state_str, profile_str, tun_str, a_str, b_str, xrun_suffix
        )
    } else {
        let rx_ch = match engine.config.node_role {
            NodeRole::Caller => 1,
            NodeRole::Answerer => 0,
        };
        let n_str = format_node_metrics(
            engine.config.node_role.label(),
            &snap.node_a,
            engine.audio_params.get_rx_rms(rx_ch),
            v42_active,
            v42bis_active,
            show_aec,
            vw_snr,
        );
        format!(
            "STATE={} | {} | tun={} | {}{}",
            state_str, profile_str, tun_str, n_str, xrun_suffix
        )
    }
}

/// Capture current telemetry (without running FFTs) and format a single-line status summary.
pub fn format_status_line(engine: &ModemEngine) -> String {
    let mut snap = TelemetrySnapshot::empty();
    let mut wave_ver = [0u64; 2];
    engine
        .telemetry
        .snapshot_into(&mut snap, None, &mut wave_ver);
    format_status_from_snapshot(engine, &snap)
}

/// Pure, testable headless command dispatcher operating directly on [`ModemEngine`].
pub fn handle_headless_command(engine: &mut ModemEngine, line: &str) -> HeadlessCmdOutcome {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return HeadlessCmdOutcome::Continue;
    }

    let upper = trimmed.to_ascii_uppercase();
    if upper.starts_with("AT") || trimmed == "+++" || upper == "A/" {
        let prev_sra = engine.config.sra_enabled;
        let out = engine.execute_at_command(trimmed);
        if engine.config.sra_enabled != prev_sra {
            engine.set_sra_enabled(engine.config.sra_enabled);
        }
        return if out.is_empty() {
            HeadlessCmdOutcome::Continue
        } else {
            HeadlessCmdOutcome::Print(out)
        };
    }

    match trimmed.to_ascii_lowercase().as_str() {
        "help" | "?" => HeadlessCmdOutcome::Print(HEADLESS_HELP_TEXT.to_string()),
        "status" => HeadlessCmdOutcome::Print(format_status_line(engine)),
        "test" => {
            engine.send_test_packet();
            HeadlessCmdOutcome::Print("Queued test packet".to_string())
        }
        "burst" => {
            engine.send_test_burst(4);
            HeadlessCmdOutcome::Print("Queued 4-packet test burst".to_string())
        }
        "redial" | "dial" => match engine.connect() {
            Ok(()) => HeadlessCmdOutcome::Print("Dialing / connecting...".to_string()),
            Err(e) => HeadlessCmdOutcome::Print(format!("Connect failed: {}", e)),
        },
        "hangup" => {
            engine.hang_up();
            HeadlessCmdOutcome::Print("Hung up".to_string())
        }
        "devices" => {
            engine.refresh_devices();
            HeadlessCmdOutcome::Print(format_audio_devices(&engine.devices))
        }
        "quit" | "exit" => HeadlessCmdOutcome::Quit,
        _ => HeadlessCmdOutcome::Print(format!(
            "Unknown command '{}'. Type 'help' for commands or 'AT...' for Hayes AT.",
            trimmed
        )),
    }
}

fn spawn_stdin_reader() -> Receiver<String> {
    let (tx, rx) = crossbeam_channel::unbounded::<String>();
    let _ = std::thread::Builder::new()
        .name("headless-stdin".to_string())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut handle = stdin.lock();
            let mut buf = String::new();
            loop {
                buf.clear();
                match handle.read_line(&mut buf) {
                    // EOF (e.g. systemd, /dev/null, or end of piped script) -> exit silently
                    // without tearing down the modem!
                    Ok(0) => break,
                    Ok(_) => {
                        if tx.send(buf.clone()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
    rx
}

fn shutdown_and_report(
    engine: &mut ModemEngine,
    snap: &mut TelemetrySnapshot,
    wave_ver: &mut [u64; 2],
    reason: &str,
) -> ExitCode {
    engine.telemetry.snapshot_into(snap, None, wave_ver);
    let final_summary = format_status_from_snapshot(engine, snap);
    tracing::info!("{}", reason);
    engine.hang_up();
    println!("Final     : {}", final_summary);
    let _ = std::io::stdout().flush();
    ExitCode::SUCCESS
}

/// Run the modem engine in headless CLI mode until `quit` or a termination signal arrives.
pub fn run_headless(mut engine: ModemEngine) -> ExitCode {
    install_signal_handler();

    print!("{}", format_startup_banner(&engine));
    let _ = std::io::stdout().flush();

    if let Err(e) = engine.connect() {
        tracing::error!("Failed to connect modem engine: {}", e);
        eprintln!(
            "Error: failed to connect modem engine: {}\nHint: run `modem-tun --list-devices` or pass `--virtual-wire` to test without audio hardware.",
            e
        );
        return ExitCode::FAILURE;
    }

    let mut cmd_rx = engine.config.headless_stdin.then(spawn_stdin_reader);
    let mut bridge_at = AtProcessor::new(
        &engine.config.dial_number,
        engine.config.monitor_enabled,
        engine.config.monitor_volume,
    );
    bridge_at.echo = false;
    bridge_at.s_regs.s8_pause_secs = engine.config.s8_pause_secs.min(60);
    bridge_at.s_regs.s10_carrier_loss_ds = engine.config.carrier_loss_ds;
    bridge_at.s_regs.s11_dtmf_ms = engine.config.dtmf_duration_ms.clamp(40, 200) as u8;
    bridge_at.s_regs.s7_carrier_wait_secs = engine.config.carrier_wait_secs.clamp(3, 90) as u8;

    let mut snap = TelemetrySnapshot::empty();
    let mut wave_ver = [0u64; 2];
    engine
        .telemetry
        .snapshot_into(&mut snap, None, &mut wave_ver);

    let mut last_state = snap.link_state;
    let mut last_stage = snap.handshake_stage.clone();
    let stats_interval = (engine.config.stats_interval_secs > 0)
        .then(|| Duration::from_secs(engine.config.stats_interval_secs));
    let mut last_stats_at = Instant::now();
    let mut redial_at: Option<Instant> = None;

    loop {
        if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
            return shutdown_and_report(
                &mut engine,
                &mut snap,
                &mut wave_ver,
                "Shutdown signal received; hanging up and releasing TUN/audio...",
            );
        }

        // Drain any external TCP / Unix PTY AT bridge commands without blocking.
        engine.poll_at_bridge(&mut bridge_at);

        // Drain any pending interactive stdin commands without blocking.
        if let Some(ref rx) = cmd_rx {
            let mut disconnected = false;
            loop {
                match rx.try_recv() {
                    Ok(line) => match handle_headless_command(&mut engine, &line) {
                        HeadlessCmdOutcome::Continue => {}
                        HeadlessCmdOutcome::Print(msg) => {
                            println!("{}", msg);
                            let _ = std::io::stdout().flush();
                        }
                        HeadlessCmdOutcome::Quit => {
                            return shutdown_and_report(
                                &mut engine,
                                &mut snap,
                                &mut wave_ver,
                                "Quit requested; hanging up and releasing TUN/audio...",
                            );
                        }
                    },
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
            if disconnected {
                // Stdin reached EOF (daemon / piped input finished); keep modem running!
                cmd_rx = None;
            }
        }

        engine
            .telemetry
            .snapshot_into(&mut snap, None, &mut wave_ver);

        if snap.link_state != last_state {
            tracing::info!(
                "Link state: {} -> {} | {}",
                last_state.label(),
                snap.link_state.label(),
                format_status_from_snapshot(&engine, &snap)
            );
            last_state = snap.link_state;
            last_stage.clone_from(&snap.handshake_stage);
            last_stats_at = Instant::now();

            if snap.link_state == LinkState::NoCarrier && engine.config.auto_redial {
                tracing::info!("Auto-redial scheduled in 3 seconds...");
                redial_at = Some(Instant::now() + Duration::from_secs(3));
            } else {
                redial_at = None;
            }
        } else if matches!(
            snap.link_state,
            LinkState::Handshaking | LinkState::WaitingForCall
        ) && snap.handshake_stage != last_stage
            && !snap.handshake_stage.is_empty()
        {
            tracing::info!("Handshake stage: {}", snap.handshake_stage);
            last_stage.clone_from(&snap.handshake_stage);
        }

        if let Some(when) = redial_at {
            if Instant::now() >= when && !SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
                redial_at = None;
                tracing::info!("Auto-redialing modem link...");
                if let Err(e) = engine.connect() {
                    tracing::error!("Auto-redial failed: {}", e);
                    redial_at = Some(Instant::now() + Duration::from_secs(3));
                }
            }
        }

        if let Some(interval) = stats_interval {
            if last_stats_at.elapsed() >= interval {
                tracing::info!("{}", format_status_from_snapshot(&engine, &snap));
                last_stats_at = Instant::now();
            }
        }

        let tick = if engine.has_at_bridge() {
            Duration::from_millis(20)
        } else {
            Duration::from_millis(100)
        };
        std::thread::sleep(tick);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, CliArgs, Vx2Profile};
    use clap::Parser;

    fn make_test_engine(args: &[&str]) -> ModemEngine {
        let cli = CliArgs::parse_from(args);
        ModemEngine::new(AppConfig::from_cli(cli))
    }

    #[test]
    fn headless_command_dispatch_handles_at_and_shortcuts() {
        let mut engine = make_test_engine(&[
            "modem-tun",
            "--headless",
            "--virtual-wire",
            "--no-tun",
            "--no-handshake",
        ]);

        // Blank line -> Continue
        assert_eq!(
            handle_headless_command(&mut engine, "   \n"),
            HeadlessCmdOutcome::Continue
        );

        // Help
        match handle_headless_command(&mut engine, "help") {
            HeadlessCmdOutcome::Print(txt) => {
                assert!(txt.contains("status"));
                assert!(txt.contains("burst"));
                assert!(txt.contains("AT..."));
            }
            other => panic!("expected Print for help, got {:?}", other),
        }
        assert!(matches!(
            handle_headless_command(&mut engine, "?"),
            HeadlessCmdOutcome::Print(_)
        ));

        // Status
        match handle_headless_command(&mut engine, "status") {
            HeadlessCmdOutcome::Print(txt) => {
                assert!(txt.contains("STATE=IDLE"));
                assert!(txt.contains("tun=dry-run"));
                assert!(txt.contains("A("));
            }
            other => panic!("expected Print for status, got {:?}", other),
        }

        // AT & ATI
        assert_eq!(
            handle_headless_command(&mut engine, "AT"),
            HeadlessCmdOutcome::Print("OK".to_string())
        );
        match handle_headless_command(&mut engine, "atI") {
            HeadlessCmdOutcome::Print(txt) => {
                assert!(txt.contains("MODEM-TUN"));
                assert!(txt.contains("OK"));
            }
            other => panic!("expected Print for ATI, got {:?}", other),
        }
        match handle_headless_command(&mut engine, "ATI6") {
            HeadlessCmdOutcome::Print(txt) => {
                assert!(txt.contains("LINK DIAGNOSTICS"));
                assert!(txt.contains("OK"));
            }
            other => panic!("expected Print for ATI6, got {:?}", other),
        }

        // AT preset & SRA mutation
        match handle_headless_command(&mut engine, "AT+MS=VX2") {
            HeadlessCmdOutcome::Print(txt) => assert!(txt.contains("OK")),
            other => panic!("expected OK for AT+MS=VX2, got {:?}", other),
        }
        assert_eq!(engine.config.preset, ModemPreset::Vx2HyperOfdm);

        match handle_headless_command(&mut engine, "AT+SRA=0") {
            HeadlessCmdOutcome::Print(txt) => assert!(txt.contains("OK")),
            other => panic!("expected OK for AT+SRA=0, got {:?}", other),
        }
        assert!(!engine.config.sra_enabled);

        // Test / burst / hangup
        assert_eq!(
            handle_headless_command(&mut engine, "test"),
            HeadlessCmdOutcome::Print("Queued test packet".to_string())
        );
        assert_eq!(
            handle_headless_command(&mut engine, "burst"),
            HeadlessCmdOutcome::Print("Queued 4-packet test burst".to_string())
        );
        assert_eq!(
            handle_headless_command(&mut engine, "hangup"),
            HeadlessCmdOutcome::Print("Hung up".to_string())
        );

        // Quit / exit
        assert_eq!(
            handle_headless_command(&mut engine, "quit"),
            HeadlessCmdOutcome::Quit
        );
        assert_eq!(
            handle_headless_command(&mut engine, "EXIT"),
            HeadlessCmdOutcome::Quit
        );

        // Unknown command
        match handle_headless_command(&mut engine, "nonexistent_cmd") {
            HeadlessCmdOutcome::Print(txt) => {
                assert!(txt.contains("Unknown command"));
                assert!(txt.contains("help"));
            }
            other => panic!("expected Print for unknown command, got {:?}", other),
        }
    }

    #[test]
    fn format_status_line_includes_profile_tun_v42_and_aec() {
        let engine = make_test_engine(&[
            "modem-tun",
            "--headless",
            "--virtual-wire",
            "--no-tun",
            "--preset",
            "vx2",
            "--duplex",
            "aec-full-duplex-mono",
        ]);

        engine.telemetry.set_link_state(LinkState::Online);
        engine
            .telemetry
            .set_negotiated_vx2_profile(Some(Vx2Profile::turbo_48k_1024qam()));
        engine.telemetry.set_v42_mode(true, true);
        engine.audio_params.set_rx_rms(1, 0.25);
        engine.audio_params.set_rx_rms(0, 0.125);
        engine.telemetry.update_node(false, |n| {
            n.interface_name = "utun4".to_string();
            n.tx_packets = 12;
            n.rx_packets = 11;
            n.tx_bps = 48_500.0;
            n.rx_bps = 44_200.0;
            n.crc_errors = 1;
            n.evm_rms_percent = 2.4;
            n.measured_snr_db = Some(36.5);
            n.v42_retransmits = 2;
            n.v42_raw_bytes = 2000;
            n.v42_wire_bytes = 1200;
            n.aec_erle_db = 24.3;
        });
        engine.telemetry.update_node(true, |n| {
            n.interface_name = "utun5".to_string();
            n.tx_packets = 11;
            n.rx_packets = 12;
            n.aec_erle_db = 22.1;
        });

        let line = format_status_line(&engine);
        assert!(line.contains("STATE=ONLINE"), "line={}", line);
        assert!(line.contains("VX2"), "line={}", line);
        assert!(line.contains("tun=utun4/utun5"), "line={}", line);
        assert!(line.contains("tx=12/48.5kbps"), "line={}", line);
        assert!(line.contains("rx=11/44.2kbps"), "line={}", line);
        assert!(line.contains("crc=1"), "line={}", line);
        assert!(line.contains("evm=2.4%"), "line={}", line);
        assert!(line.contains("snr=36.5dB"), "line={}", line);
        assert!(line.contains("dBFS"), "line={}", line);
        assert!(line.contains("retx=2"), "line={}", line);
        assert!(line.contains("comp=40%"), "line={}", line);
        assert!(line.contains("aec=24.3dB"), "line={}", line);
        assert!(line.contains("B("), "line={}", line);
        assert!(!line.contains("xrun="), "xrun should be hidden when 0/0: {}", line);

        // Non-zero XRUN counters surface cleanly in status output.
        engine.telemetry.set_audio_xruns(3, 5);
        let line_xrun = format_status_line(&engine);
        assert!(
            line_xrun.contains("xrun=3/5"),
            "expected xrun=3/5 in status line: {}",
            line_xrun
        );
    }

    #[test]
    fn format_audio_devices_highlights_virtual_loopback_or_hints_when_missing() {
        let with_bh = AudioDeviceInventory {
            output_devices: vec!["MacBook Pro Speakers".into(), "BlackHole 2ch".into()],
            input_devices: vec!["MacBook Pro Microphone".into(), "BlackHole 2ch".into()],
            duplex_devices: vec!["BlackHole 2ch".into()],
        };
        let out_bh = format_audio_devices(&with_bh);
        assert!(out_bh.contains("[virtual loopback]"));
        assert!(out_bh.contains("[recommended loopback]"));
        assert!(out_bh.contains("Recommended Virtual Loopback Pair:"));

        let with_vbcable = AudioDeviceInventory {
            output_devices: vec!["Speakers".into(), "CABLE Input (VB-Audio Virtual Cable)".into()],
            input_devices: vec!["Microphone".into(), "CABLE Output (VB-Audio Virtual Cable)".into()],
            duplex_devices: vec![],
        };
        let out_vb = format_audio_devices(&with_vbcable);
        assert!(out_vb.contains("TX (--output-device): CABLE Input"));
        assert!(out_vb.contains("RX (--input-device) : CABLE Output"));

        let none = AudioDeviceInventory {
            output_devices: vec!["Built-in Speakers".into()],
            input_devices: vec!["Built-in Mic".into()],
            duplex_devices: vec![],
        };
        let out_none = format_audio_devices(&none);
        assert!(out_none.contains("No virtual audio loopback cable detected"));
        assert!(out_none.contains("--virtual-wire"));
        assert!(out_none.contains("blackhole-2ch"));
        assert!(out_none.contains("VB-Audio"));
        assert!(out_none.contains("module-null-sink"));
    }

    #[test]
    fn format_startup_banner_surfaces_notice_and_network_info() {
        let mut engine = make_test_engine(&[
            "modem-tun",
            "loopback",
            "--headless",
            "--preset",
            "vx2",
            "--local-ip",
            "10.77.0.1",
            "--peer-ip",
            "10.77.0.2",
            "--node-b-local-ip",
            "10.77.1.1",
            "--node-b-peer-ip",
            "10.77.1.2",
            "--room-echo",
            "--room-echo-delay-ms",
            "20",
            "--virtual-wire",
        ]);
        engine.auto_virtual_wire_notice =
            Some("No virtual audio cable detected; using built-in Virtual Wire.".to_string());

        let banner = format_startup_banner(&engine);
        assert!(banner.contains("HEADLESS MODE"));
        assert!(banner.contains("10.77.0.1 -> 10.77.0.2"));
        assert!(banner.contains("10.77.1.1 -> 10.77.1.2"));
        assert!(banner.contains("RoomEcho=ON (20ms)"));
        assert!(banner.contains("No virtual audio cable detected"));
        assert!(banner.contains("ping"));

        // Verify UDP PCM, WAV recording, and AT Bridge display in startup banner.
        let udp_engine = make_test_engine(&[
            "modem-tun",
            "node",
            "--headless",
            "--no-tun",
            "--audio-udp-bind",
            "127.0.0.1:19401",
            "--audio-udp-peer",
            "127.0.0.1:19402",
            "--udp-g711",
            "--record-wav",
            "/tmp/test_modem.wav",
            "--at-tcp",
            "127.0.0.1:2323",
        ]);
        let udp_banner = format_startup_banner(&udp_engine);
        assert!(udp_banner.contains("UDP PCM"), "banner={}", udp_banner);
        assert!(udp_banner.contains("G.711"), "banner={}", udp_banner);
        assert!(udp_banner.contains("WAV Rec"), "banner={}", udp_banner);
        assert!(udp_banner.contains("AT Bridge"), "banner={}", udp_banner);
    }
}
