//! Cross-platform Help & Command reference dialog (with one-click copy) and About window.

use std::time::Instant;

use imgui::Ui;

use crate::engine::ModemEngine;

use super::theme::{EL_BRIGHT, EL_HOT, EL_MUTED};
use super::DashboardState;

fn render_copyable_cmd(
    ui: &Ui,
    id: &'static str,
    label: &str,
    cmd: &str,
    state: &mut DashboardState,
) {
    let avail_w = ui.content_region_avail()[0];
    let start_x = ui.cursor_pos()[0];
    render_copyable_cmd_at(ui, start_x, avail_w, 68.0, 48.0, id, label, cmd, state);
}

#[allow(clippy::too_many_arguments)]
fn render_copyable_cmd_at(
    ui: &Ui,
    start_x: f32,
    col_w: f32,
    label_w: f32,
    btn_w: f32,
    id: &'static str,
    label: &str,
    cmd: &str,
    state: &mut DashboardState,
) {
    let input_w = (col_w - label_w - btn_w - 12.0).max(80.0);

    ui.align_text_to_frame_padding();
    ui.text_colored(EL_MUTED, label);
    ui.same_line_with_pos(start_x + label_w);

    let mut buf = cmd.to_string();
    ui.set_next_item_width(input_w);
    ui.input_text(format!("##cmd_{}", id), &mut buf)
        .read_only(true)
        .build();

    ui.same_line();
    let is_copied = state
        .copied_hint
        .map(|(k, until)| k == id && Instant::now() < until)
        .unwrap_or(false);
    let btn_lbl = if is_copied {
        format!("OK##cp_{}", id)
    } else {
        format!("Copy##cp_{}", id)
    };
    if ui.button_with_size(&btn_lbl, [btn_w, 0.0]) {
        ui.set_clipboard_text(cmd);
        state.copied_hint = Some((id, Instant::now() + std::time::Duration::from_millis(1200)));
    }
}

fn render_copyable_cmd_grid(
    ui: &Ui,
    items: &[(&'static str, &str, &str)],
    state: &mut DashboardState,
) {
    let avail_w = ui.content_region_avail()[0];
    if avail_w < 500.0 {
        for &(id, label, cmd) in items {
            render_copyable_cmd(ui, id, label, cmd, state);
        }
        return;
    }
    let gap = 12.0;
    let col_w = (avail_w - gap) * 0.5;
    let base_x = ui.cursor_pos()[0];
    for pair in items.chunks(2) {
        let (id0, lbl0, cmd0) = pair[0];
        render_copyable_cmd_at(ui, base_x, col_w, 60.0, 44.0, id0, lbl0, cmd0, state);
        if let Some(&(id1, lbl1, cmd1)) = pair.get(1) {
            ui.same_line_with_pos(base_x + col_w + gap);
            render_copyable_cmd_at(
                ui,
                base_x + col_w + gap,
                col_w,
                60.0,
                44.0,
                id1,
                lbl1,
                cmd1,
                state,
            );
        }
    }
}

pub(super) fn render_help_content(ui: &Ui, engine: &ModemEngine, state: &mut DashboardState) {
    let copy_key = if cfg!(target_os = "macos") {
        "Cmd+C"
    } else {
        "Ctrl+C"
    };
    ui.text_colored(EL_HOT, "MODEM-TUN - CROSS-PLATFORM GUIDE");
    ui.text_colored(
        EL_MUTED,
        format!(
            "Click [Copy] or select any command field and press {}.",
            copy_key
        ),
    );
    ui.separator();

    if let Some(_tb) = ui.tab_bar("##help_tabs") {
        if let Some(_t) = ui.tab_item("Quick Start") {
            let peer_ip = engine.config.peer_ip.trim();
            let srv_bind_ip = if engine.config.is_loopback {
                engine.config.node_b_local_ip.trim()
            } else {
                engine.config.local_ip.trim()
            };
            let ping_cmd = format!("ping {}", peer_ip);
            let http_cmd = format!("python3 -m http.server --bind {} 8080", srv_bind_ip);
            let curl_cmd = format!("curl -v http://{}:8080/", peer_ip);
            let nc_srv_cmd = format!("nc -l {} 9000", srv_bind_ip);
            let nc_cli_cmd = format!("nc {} 9000", peer_ip);

            ui.text_colored(EL_HOT, "1. Dry-Run Demo (Any OS, No Admin / No Cable)");
            ui.text_wrapped(
                "Enable 'Virtual Wire' (Modem tab) + 'No TUN (Dry-Run)' (Net & Link tab), choose any preset (V.29, V.32, V.X1 80k, or V.X2 HyperOFDM 170k), click DIAL / CONNECT, then click 'Burst x4' and drag the SNR slider.",
            );
            ui.spacing();

            ui.text_colored(EL_HOT, "2. IP Traffic Tests (Active Configured IPs)");
            render_copyable_cmd(ui, "qs_ping", "Ping", &ping_cmd, state);
            render_copyable_cmd(ui, "qs_http", "HTTP Srv", &http_cmd, state);
            render_copyable_cmd(ui, "qs_curl", "Curl", &curl_cmd, state);
            render_copyable_cmd(ui, "qs_nc_s", "NC Srv", &nc_srv_cmd, state);
            render_copyable_cmd(ui, "qs_nc_c", "NC Cli", &nc_cli_cmd, state);

            ui.spacing();
            ui.text_colored(EL_HOT, "3. Headless CLI & Status LEDs");
            render_copyable_cmd(ui, "qs_devs", "Devices", "modem-tun --list-devices", state);
            render_copyable_cmd(
                ui,
                "qs_head",
                "Headless",
                "modem-tun --headless --virtual-wire --no-tun --preset vx2",
                state,
            );
            ui.text_wrapped(
                "LEDs: PWR | OH | CD | SD/RD | EC (V.42 ARQ) | DC (V.42bis) | ERR (CRC). Drag titles to dock; Layout -> Default Layout resets.",
            );
        }

        if let Some(_t) = ui.tab_item("Headless") {
            ui.text_colored(EL_HOT, "Headless Server / SSH / Daemon Mode");
            ui.text_wrapped(
                "Run without a display or GPU using --headless. Ctrl+C / SIGTERM cleanly hangs up and removes virtual TUN routes. Interactive stdin accepts AT commands plus: status, test, burst, redial, hangup, devices, quit.",
            );
            ui.spacing();
            render_copyable_cmd(ui, "hl_devs", "Devices", "modem-tun --list-devices", state);
            render_copyable_cmd(
                ui,
                "hl_demo",
                "VX2 Sim",
                "modem-tun --headless --virtual-wire --no-tun --preset vx2 --stats-interval 5",
                state,
            );
            render_copyable_cmd(
                ui,
                "hl_aec",
                "AEC Sim",
                "modem-tun --headless --virtual-wire --no-tun --preset v32-9600 --duplex aec-full-duplex-mono --room-echo --room-echo-delay-ms 18",
                state,
            );
            render_copyable_cmd(
                ui,
                "hl_node",
                "Node",
                "sudo modem-tun --headless node --role answerer --preset v22bis --duplex fdd-mono --auto-redial --no-stdin",
                state,
            );
            render_copyable_cmd(
                ui,
                "hl_udp",
                "UDP PCM",
                "modem-tun node --role caller --headless --no-tun --audio-udp-bind 127.0.0.1:19401 --audio-udp-peer 127.0.0.1:19402 --udp-g711",
                state,
            );
            render_copyable_cmd(
                ui,
                "hl_exec",
                "ExtPipe",
                "modem-tun --headless --no-tun --audio-exec \"./pcm-bridge\"",
                state,
            );
            render_copyable_cmd(
                ui,
                "hl_wav",
                "Rec WAV",
                "modem-tun --headless --virtual-wire --no-tun --voip-g711 --record-wav call.wav",
                state,
            );
            render_copyable_cmd(
                ui,
                "hl_tcp",
                "AT TCP",
                "modem-tun --headless --virtual-wire --no-tun --at-tcp 127.0.0.1:2323",
                state,
            );
            render_copyable_cmd(
                ui,
                "hl_pty",
                "Unix PTY",
                "modem-tun --headless --virtual-wire --no-tun --pty /tmp/ttyModem0",
                state,
            );
            ui.spacing();
            ui.text_wrapped(
                "Tip: Pass --no-stdin for daemons, --auto-redial to retry after NO CARRIER, and --no-profile to skip saved profile.ini.",
            );
        }

        if let Some(_t) = ui.tab_item("AT Commands") {
            ui.text_colored(EL_HOT, "Hayes / ITU-T V.250 AT Command Reference");
            ui.text_wrapped(
                "Use the 'AT Terminal' window, stdin in --headless, or external --at-tcp / --pty bridges. Regions (+GCI): B5=USA, 26=CN, FD=EU, B4=UK, 00=JP.",
            );
            ui.spacing();
            render_copyable_cmd_grid(
                ui,
                &[
                    ("at_dial", "ToneDial", "ATDT 1145141919"),
                    ("at_pulse", "PulseDial", "ATDP 555,1234"),
                    ("at_gci", "Region", "AT+GCI=26"),
                    ("at_gmi", "Ident", "AT+GMI"),
                    ("at_vx2", "Set V.X2", "AT+MS=VX2"),
                    ("at_vx1", "Set V.X1", "AT+MS=VX1"),
                    ("at_aec", "AEC 2W", "AT+DUP=AEC"),
                    ("at_aecq", "AEC Info", "AT+AEC?"),
                    ("at_sra", "SRA On", "AT+SRA=1"),
                    ("at_v42", "V.42+DC", "AT&Q5 %C1"),
                    ("at_diag", "Link Info", "ATI6"),
                    ("at_prof", "Profile", "AT&V"),
                    ("at_save", "Save Cfg", "AT&W"),
                    ("at_fact", "Defaults", "AT&F"),
                    ("at_sreg", "S-Regs", "ATS11=68 S7=15 S8=2"),
                    ("at_hup", "Hang Up", "ATH"),
                ],
                state,
            );
            ui.spacing();
            {
                let _muted = ui.push_style_color(imgui::StyleColor::Text, EL_MUTED);
                ui.text_wrapped(
                    "Online escape: send '+++' to enter command mode; AT\\N0..5 aliases V.42 error control; ATX0..4 sets result codes.",
                );
            }
        }

        if let Some(_t) = ui.tab_item("macOS") {
            ui.text_colored(EL_HOT, "macOS Setup (utun + BlackHole 2ch)");
            ui.text_wrapped(
                "1. Install BlackHole 2ch virtual audio driver (brew install blackhole-2ch).",
            );
            ui.text_wrapped("2. Run with sudo so macOS permits PF_SYSTEM utun creation:");
            render_copyable_cmd(
                ui,
                "mac_vx2",
                "V.X2",
                "sudo modem-tun loopback --preset vx2 --mtu 1500 --monitor",
                state,
            );
            render_copyable_cmd(
                ui,
                "mac_lb",
                "V.X1",
                "sudo modem-tun loopback --preset vx1 --monitor",
                state,
            );
            render_copyable_cmd(
                ui,
                "mac_v32",
                "V.32",
                "sudo modem-tun loopback --preset v32-9600 --monitor",
                state,
            );
            ui.spacing();
            ui.text_colored(EL_HOT, "Acoustic Interference Injection (BlackHole 2ch)");
            render_copyable_cmd(
                ui,
                "mac_say",
                "Voice",
                "say -a \"BlackHole 2ch\" \"Testing acoustic interference on the modem line\"",
                state,
            );
        }

        if let Some(_t) = ui.tab_item("Windows") {
            ui.text_colored(EL_HOT, "Windows Setup (Wintun + VB-Audio Virtual Cable)");
            ui.text_wrapped(
                "1. For IP routing (TUN): download wintun.dll (from wintun.net) matching your CPU arch and place it next to modem-tun.exe.",
            );
            ui.text_wrapped(
                "2. For single-PC loopback: install VB-Audio Virtual Cable (CABLE Input / CABLE Output). WASAPI 44.1/48 kHz resampling is automatic.",
            );
            ui.text_wrapped("3. Launch from an Administrator PowerShell:");
            render_copyable_cmd(
                ui,
                "win_vx2",
                "V.X2",
                "modem-tun.exe loopback --preset vx2 --mtu 1500 --monitor",
                state,
            );
            render_copyable_cmd(
                ui,
                "win_lb",
                "V.X1",
                "modem-tun.exe loopback --preset vx1 --monitor",
                state,
            );
            render_copyable_cmd(
                ui,
                "win_dry",
                "Dry-Run",
                "modem-tun.exe loopback --no-tun --virtual-wire --monitor",
                state,
            );
            let win_ping_cmd = format!("ping -n 5 {}", engine.config.peer_ip.trim());
            render_copyable_cmd(ui, "win_ping", "Ping", &win_ping_cmd, state);
        }

        if let Some(_t) = ui.tab_item("Linux") {
            ui.text_colored(EL_HOT, "Linux Setup (/dev/net/tun + PipeWire / PulseAudio)");
            ui.text_wrapped(
                "1. Create a stereo virtual loopback sink (PipeWire/PulseAudio) for single-host loopback:",
            );
            render_copyable_cmd(
                ui,
                "lin_sink",
                "NullSink",
                "pactl load-module module-null-sink sink_name=modem_cable channels=2 rate=48000",
                state,
            );
            ui.text_wrapped("2. Run with sudo (or grant CAP_NET_ADMIN to the binary):");
            render_copyable_cmd(
                ui,
                "lin_cap",
                "SetCap",
                "sudo setcap cap_net_admin+eip modem-tun",
                state,
            );
            render_copyable_cmd(
                ui,
                "lin_lb",
                "V.X2",
                "sudo modem-tun loopback --preset vx2 --mtu 1500 --monitor",
                state,
            );
            ui.text_wrapped(
                "3. In Control, pick the null sink for Audio Out and its 'Monitor of ...' for Audio In.",
            );
        }

        if let Some(_t) = ui.tab_item("Speaker+Mic") {
            ui.text_colored(EL_HOT, "Two-Device Real Air (Speaker + Microphone) Guide");
            ui.text_wrapped(
                "IMPORTANT: Disable OS Voice Isolation / Mic Noise Suppression / Acoustic Echo Cancellation on both devices (they filter out modem tones!).",
            );
            ui.spacing();

            ui.text_colored(EL_HOT, "Option A: Full-Duplex FDD Mono (Recommended First Test)");
            ui.text_wrapped(
                "Bell 103, V.21, V.22, and V.22bis split Caller & Answerer into separate bands (>55 dB isolation), allowing true simultaneous TX/RX over one room:",
            );
            render_copyable_cmd(
                ui,
                "sm_fdd_a",
                "Answer",
                "sudo modem-tun node --role answerer --preset v22bis --duplex fdd-mono --rx-agc",
                state,
            );
            render_copyable_cmd(
                ui,
                "sm_fdd_c",
                "Caller",
                "sudo modem-tun node --role caller --preset v22bis --duplex fdd-mono --rx-agc",
                state,
            );

            ui.spacing();
            ui.text_colored(EL_HOT, "Option B: Half-Duplex Mono Acoustic (V.32 / V.X1 / V.X2)");
            ui.text_wrapped(
                "Uses TX-mutes-RX Echo Blanking (default 260 ms) + Carrier Sense so single-band high-speed modes never loop their own speaker echo:",
            );
            render_copyable_cmd(
                ui,
                "sm_hd_a",
                "Answer",
                "sudo modem-tun node --role answerer --preset vx2 --duplex half-duplex-mono --rx-agc",
                state,
            );
            render_copyable_cmd(
                ui,
                "sm_hd_c",
                "Caller",
                "sudo modem-tun node --role caller --preset vx2 --duplex half-duplex-mono --rx-agc",
                state,
            );

            ui.spacing();
            ui.text_colored(EL_HOT, "Option C: 2-Wire AEC Full-Duplex Mono [Experimental] (V.32 / V.X1 / V.X2)");
            ui.text_wrapped(
                "Runs PBFDAF-MDF Adaptive Acoustic Echo Cancellation + alternating EC-TRN calibration so both ends transmit simultaneously on ONE mono channel:",
            );
            render_copyable_cmd(
                ui,
                "sm_aec_a",
                "Answer",
                "sudo modem-tun node --role answerer --preset vx2 --duplex aec-full-duplex-mono --rx-agc",
                state,
            );
            render_copyable_cmd(
                ui,
                "sm_aec_c",
                "Caller",
                "sudo modem-tun node --role caller --preset vx2 --duplex aec-full-duplex-mono --rx-agc",
                state,
            );

            ui.spacing();
            ui.text_wrapped(format!(
                "Steps: 1) Select Speakers (Audio Out) & Mic (Audio In) on both PCs. 2) Click DIAL on Answerer first, then Caller. 3) Keep RX VU meter between -18 and -4 dBFS (no red clip). 4) On Caller: ping {}.",
                engine.config.peer_ip.trim()
            ));
        }
    }

    ui.separator();
    let _muted = ui.push_style_color(imgui::StyleColor::Text, EL_MUTED);
    ui.text_wrapped(format!(
        "OS: {} | Mode: {} | Preset: {} | Duplex: {} | MTU: {}",
        std::env::consts::OS,
        if engine.config.is_loopback {
            "Loopback"
        } else {
            engine.config.node_role.label()
        },
        engine.config.preset.label(),
        engine.config.duplex.label(),
        engine.config.mtu
    ));
}

pub(super) fn render_about_content(ui: &Ui, close_clicked: &mut bool) {
    ui.text_colored(EL_HOT, format!("MODEM-TUN v{}", env!("CARGO_PKG_VERSION")));
    ui.text_colored(
        EL_BRIGHT,
        "Cross-Platform IP-over-Audio Acoustic & Wideband Modem",
    );
    ui.separator();

    ui.text_colored(EL_HOT, "CREDITS & AUTHORS");
    ui.bullet_text("ciisaichan  - Project Creator, Concept, Direction & Hardware Testing");
    ui.bullet_text("Gemini Neon - Co-Author, DSP / OFDM / QC-LDPC / GUI Engineering");
    ui.spacing();

    ui.text_colored(EL_HOT, "MODEM STANDARDS & ORIGINAL PROTOCOLS");
    ui.text_wrapped(
        "Historical PSTN: Bell 103, ITU-T V.21, Bell 202, V.22, V.22bis, V.29, V.32 & live V.8/V.34 acoustic handshakes.",
    );
    ui.text_wrapped(
        "Modern Wideband: V.X1 HyperBand v1.0 (80 kbps 32-Cross QAM) & V.X2 HyperOFDM v2.0 (169k net / 193k raw 1024-QAM DMT-OFDM + QC-LDPC).",
    );
    ui.spacing();

    ui.text_colored(EL_HOT, "ACKNOWLEDGEMENTS");
    ui.bullet_text("Dear ImGui, imgui-rs, imgui-wgpu, wgpu & winit (Docking UI)");
    ui.bullet_text("cpal, ringbuf, rustfft, crc32fast & clap (Audio & DSP Stack)");
    ui.bullet_text("BlackHole (Existential Audio), Wintun (WireGuard), VB-Cable & PipeWire");
    ui.bullet_text("Inspired by minimodem, Bell Labs & ITU-T V-series specifications");
    ui.spacing();

    ui.separator();
    ui.text_colored(
        EL_MUTED,
        format!(
            "Built with Rust | Target OS: {} ({})",
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
    );
    ui.spacing();
    let btn_w = 88.0;
    let avail = ui.content_region_avail()[0];
    if avail > btn_w {
        ui.set_cursor_pos([ui.cursor_pos()[0] + avail - btn_w, ui.cursor_pos()[1]]);
    }
    if ui.button_with_size("Close##about_close", [btn_w, 0.0]) {
        *close_clicked = true;
    }
}
