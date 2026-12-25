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
    let label_w = 68.0;
    let btn_w = 48.0;
    let input_w = (avail_w - label_w - btn_w - 12.0).max(120.0);

    ui.text_colored(EL_MUTED, format!("{:<8}", label));
    ui.same_line_with_pos(label_w);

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
            ui.text_colored(EL_HOT, "1. Dry-Run Demo (Any OS, No Admin / No Cable)");
            ui.text_wrapped(
                "Select 'Virtual Wire' + 'Dry-Run (No TUN)', choose any preset (e.g. V.29, V.32, V.X1 80k, or V.X2 HyperOFDM 170k), click DIAL / CONNECT, then click 'Burst x4' and drag the SNR slider.",
            );
            ui.spacing();

            ui.text_colored(EL_HOT, "2. IP Traffic Tests (Once Link is ONLINE)");
            render_copyable_cmd(ui, "qs_ping", "Ping", "ping 10.66.0.2", state);
            render_copyable_cmd(
                ui,
                "qs_http",
                "HTTP Srv",
                "python3 -m http.server --bind 10.66.1.1 8080",
                state,
            );
            render_copyable_cmd(
                ui,
                "qs_curl",
                "Curl",
                "curl -v http://10.66.0.2:8080/",
                state,
            );
            render_copyable_cmd(ui, "qs_nc_s", "NC Srv", "nc -l 10.66.1.1 9000", state);
            render_copyable_cmd(ui, "qs_nc_c", "NC Cli", "nc 10.66.0.2 9000", state);

            ui.spacing();
            ui.text_colored(EL_HOT, "3. Status LEDs & Docking");
            ui.text_wrapped(
                "PWR: Power | OH: Off-Hook | CD: Carrier | SD/RD: Data | EC: V.42 ARQ | DC: V.42bis | ERR: CRC",
            );
            ui.text_wrapped(
                "Drag window titles to dock, tile, or tab. Use Layout -> Default Layout to reset.",
            );
        }

        if let Some(_t) = ui.tab_item("AT Commands") {
            ui.text_colored(EL_HOT, "Hayes / ITU-T V.250 AT Command Reference");
            ui.text_wrapped(
                "Open the dockable 'AT Terminal' window to control the modem like a real serial DCE. Compound chains (e.g. ATZ E1 V1 M1 L2 &Q5 %C1) are supported.",
            );
            ui.spacing();
            render_copyable_cmd(ui, "at_dial", "Dial", "ATDT 1145141919", state);
            render_copyable_cmd(ui, "at_vx2", "Set V.X2", "AT+MS=VX2", state);
            render_copyable_cmd(ui, "at_vx1", "Set V.X1", "AT+MS=VX1", state);
            render_copyable_cmd(ui, "at_aec", "AEC 2W", "AT+DUP=AEC", state);
            render_copyable_cmd(ui, "at_aecq", "AEC Info", "AT+AEC?", state);
            render_copyable_cmd(ui, "at_sra", "SRA On", "AT+SRA=1", state);
            render_copyable_cmd(ui, "at_v42", "V.42+DC", "AT&Q5 %C1", state);
            render_copyable_cmd(ui, "at_diag", "Link Info", "ATI6", state);
            render_copyable_cmd(ui, "at_prof", "Profile", "AT&V", state);
            render_copyable_cmd(ui, "at_sreg", "S-Regs", "ATS11=68 S7=15", state);
            render_copyable_cmd(ui, "at_esc", "Escape", "+++", state);
            render_copyable_cmd(ui, "at_hup", "Hang Up", "ATH", state);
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
            render_copyable_cmd(
                ui,
                "win_ping",
                "Ping",
                "ping -n 5 10.66.0.2",
                state,
            );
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
            ui.text_colored(EL_HOT, "Option C: True 2-Wire AEC Full-Duplex Mono (V.32 / V.X1 / V.X2)");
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
            ui.text_wrapped(
                "Steps: 1) Select Speakers (Audio Out) & Mic (Audio In) on both PCs. 2) Click DIAL on Answerer first, then Caller. 3) Keep RX VU meter between -18 and -4 dBFS (no red clip). 4) On Caller: ping 10.66.0.2.",
            );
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
