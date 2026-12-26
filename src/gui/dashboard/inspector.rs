//! Telemetry inspection windows: Node A/B cards, scrollable Packet Inspector table,
//! Event Log, and interactive Hayes/V.250 AT Command Terminal.

use imgui::{TableColumnFlags, TableFlags, Ui};

use crate::at::{AtLineKind, AtMode};
use crate::engine::ModemEngine;
use crate::telemetry::{NodeTelemetry, TelemetrySnapshot};

use super::theme::{EL_BG_GLASS, EL_BRIGHT, EL_CRIT, EL_HOT, EL_MID, EL_MUTED, EL_ORANGE};
use super::DashboardState;

pub(super) fn render_node_content(ui: &Ui, node: &NodeTelemetry, accent: [f32; 4]) {
    ui.text_colored(accent, &node.interface_name);
    ui.same_line();
    ui.text_colored(
        EL_MUTED,
        format!("| {} -> {}", node.local_ip, node.peer_ip),
    );
    ui.separator();

    ui.text(format!(
        "TX: {:4} pkts  ({:7} B)  {:6.0} bps",
        node.tx_packets, node.tx_bytes, node.tx_bps
    ));
    ui.text(format!(
        "RX: {:4} pkts  ({:7} B)  {:6.0} bps",
        node.rx_packets, node.rx_bytes, node.rx_bps
    ));
    let snr_str = match node.measured_snr_db {
        Some(v) => format!(" Probe:{:.1}dB", v),
        None => String::new(),
    };
    let bw_str = match node.measured_fmax_hz {
        Some(f) if f > 4_000.0 => format!(" BW:{:.1}k", f / 1000.0),
        _ => String::new(),
    };
    let _mid_col = ui.push_style_color(imgui::StyleColor::Text, EL_MID);
    ui.text_wrapped(format!(
        "Q:{} Sync:{} Retx:{} DC:{:.2}x CRC:{} Hdr:{}{}{}",
        node.tx_queue_depth,
        node.sync_locks,
        node.v42_retransmits,
        node.compression_ratio(),
        node.crc_errors,
        node.header_errors,
        snr_str,
        bw_str
    ));
}

pub(super) fn render_packets_content(
    ui: &Ui,
    engine: &ModemEngine,
    snap: &TelemetrySnapshot,
    state: &mut DashboardState,
) {
    ui.checkbox("Auto-scroll##pkts", &mut state.auto_scroll_packets);
    ui.same_line();
    if ui.small_button("Clear##pkts_clr") {
        engine.telemetry.clear_packets();
    }
    ui.same_line();
    ui.text_colored(EL_MUTED, format!("{} frames", snap.packets.len()));

    let flags = TableFlags::BORDERS | TableFlags::ROW_BG | TableFlags::SCROLL_Y | TableFlags::RESIZABLE;
    let avail = ui.content_region_avail();
    if let Some(_t) = ui.begin_table_with_sizing("##pkt_table", 7, flags, avail, 0.0) {
        ui.table_setup_scroll_freeze(0, 1);
        ui.table_setup_column_with(imgui::TableColumnSetup {
            name: "Time",
            flags: TableColumnFlags::WIDTH_FIXED,
            init_width_or_weight: 56.0,
            ..Default::default()
        });
        ui.table_setup_column_with(imgui::TableColumnSetup {
            name: "Dir",
            flags: TableColumnFlags::WIDTH_FIXED,
            init_width_or_weight: 54.0,
            ..Default::default()
        });
        ui.table_setup_column_with(imgui::TableColumnSetup {
            name: "Proto",
            flags: TableColumnFlags::WIDTH_FIXED,
            init_width_or_weight: 56.0,
            ..Default::default()
        });
        ui.table_setup_column_with(imgui::TableColumnSetup {
            name: "Summary",
            flags: TableColumnFlags::WIDTH_STRETCH,
            init_width_or_weight: 1.0,
            ..Default::default()
        });
        ui.table_setup_column_with(imgui::TableColumnSetup {
            name: "Size",
            flags: TableColumnFlags::WIDTH_FIXED,
            init_width_or_weight: 48.0,
            ..Default::default()
        });
        ui.table_setup_column_with(imgui::TableColumnSetup {
            name: "Air",
            flags: TableColumnFlags::WIDTH_FIXED,
            init_width_or_weight: 54.0,
            ..Default::default()
        });
        ui.table_setup_column_with(imgui::TableColumnSetup {
            name: "CRC",
            flags: TableColumnFlags::WIDTH_FIXED,
            init_width_or_weight: 38.0,
            ..Default::default()
        });
        ui.table_headers_row();

        for pkt in snap.packets.iter() {
            ui.table_next_row();
            ui.table_next_column();
            ui.text_colored(EL_MUTED, format!("{:6.2}s", pkt.timestamp_sec));
            ui.table_next_column();
            ui.text(&pkt.direction);
            ui.table_next_column();
            ui.text_colored(EL_HOT, &pkt.protocol);
            ui.table_next_column();
            ui.text(&pkt.summary);
            ui.table_next_column();
            ui.text(format!("{} B", pkt.size_bytes));
            ui.table_next_column();
            ui.text_colored(EL_MID, format!("{:.0} ms", pkt.airtime_ms));
            ui.table_next_column();
            if pkt.crc_ok {
                ui.text_colored(EL_HOT, "OK");
            } else {
                ui.text_colored(EL_CRIT, "BAD");
            }
        }

        if state.auto_scroll_packets && ui.scroll_y() >= ui.scroll_max_y() - 20.0 {
            ui.set_scroll_here_y();
        }
    }
}

pub(super) fn render_logs_content(
    ui: &Ui,
    engine: &ModemEngine,
    snap: &TelemetrySnapshot,
    state: &mut DashboardState,
) {
    ui.checkbox("Auto-scroll##logs", &mut state.auto_scroll_logs);
    ui.same_line();
    if ui.small_button("Clear##logs_clr") {
        engine.telemetry.clear_logs();
    }
    ui.same_line();
    ui.text_colored(EL_MUTED, format!("{} entries", snap.logs.len()));

    ui.child_window("##log_scroll").border(true).build(|| {
        for line in snap.logs.iter() {
            ui.text_wrapped(line.as_ref());
        }
        if state.auto_scroll_logs && ui.scroll_y() >= ui.scroll_max_y() - 20.0 {
            ui.set_scroll_here_y();
        }
    });
}

pub(super) fn render_at_terminal_content(ui: &Ui, engine: &mut ModemEngine, state: &mut DashboardState) {
    // Top micro-toolbar: DTE/DCE mode badge + one-click Hayes macros.
    let mode_col = match state.at.mode {
        AtMode::Command => EL_BRIGHT,
        AtMode::OnlineData => EL_HOT,
        AtMode::OnlineCommand => EL_ORANGE,
    };
    ui.text_colored(mode_col, format!("[{}]", state.at.mode.label()));

    let mut run_macro: Option<String> = None;
    ui.same_line();
    if ui.small_button("ATDT##at_m1") {
        run_macro = Some(format!("ATDT {}", engine.config.dial_number));
    }
    ui.same_line();
    if ui.small_button("ATH##at_m2") {
        if state.at.mode == AtMode::OnlineData {
            state.at.execute_line("+++", engine);
        }
        run_macro = Some("ATH".to_string());
    }
    ui.same_line();
    if ui.small_button("ATI6##at_m3") {
        if state.at.mode == AtMode::OnlineData {
            state.at.execute_line("+++", engine);
        }
        run_macro = Some("ATI6".to_string());
    }
    ui.same_line();
    if ui.small_button("AT&V##at_m4") {
        if state.at.mode == AtMode::OnlineData {
            state.at.execute_line("+++", engine);
        }
        run_macro = Some("AT&V".to_string());
    }
    ui.same_line();
    if ui.small_button("+++##at_m5") {
        run_macro = Some("+++".to_string());
    }
    ui.same_line();
    if ui.small_button("AT?##at_m6") {
        if state.at.mode == AtMode::OnlineData {
            state.at.execute_line("+++", engine);
        }
        run_macro = Some("AT?".to_string());
    }
    ui.same_line();
    if ui.small_button("Clr##at_clr") {
        state.at.clear();
    }

    if let Some(cmd) = run_macro {
        state.at.execute_line(&cmd, engine);
        state.at_scroll_to_bottom = true;
    }

    // Scrollable retro amber serial transcript leaving exact room for the bottom AT> prompt row.
    let avail = ui.content_region_avail();
    let footer_h = ui.frame_height_with_spacing() + 4.0;
    let scroll_h = (avail[1] - footer_h).max(60.0);

    let _bg = ui.push_style_color(imgui::StyleColor::ChildBg, EL_BG_GLASS);
    ui.child_window("##at_scroll")
        .size([0.0, scroll_h])
        .border(true)
        .build(|| {
            for line in &state.at.lines {
                let col = match line.kind {
                    AtLineKind::Banner => EL_HOT,
                    AtLineKind::Command => EL_BRIGHT,
                    AtLineKind::Ok => EL_HOT,
                    AtLineKind::Info => EL_MID,
                    AtLineKind::ResultConnect => EL_HOT,
                    AtLineKind::Error => EL_CRIT,
                };
                let _tc = ui.push_style_color(imgui::StyleColor::Text, col);
                ui.text_wrapped(&line.text);
            }
            if state.at_scroll_to_bottom {
                ui.set_scroll_here_y_with_ratio(1.0);
                state.at_scroll_to_bottom = false;
            }
        });
    drop(_bg);

    // Bottom DTE prompt input line with Enter-to-send & Up/Down history recall.
    let prompt = match state.at.mode {
        AtMode::OnlineData => "TX>",
        _ => "AT>",
    };
    ui.text_colored(EL_HOT, prompt);
    ui.same_line();
    let send_w = 48.0;
    let input_w = (ui.content_region_avail()[0] - send_w - 6.0).max(80.0);
    if state.at_refocus_input {
        ui.set_keyboard_focus_here();
        state.at_refocus_input = false;
    }
    ui.set_next_item_width(input_w);
    let submitted = ui
        .input_text("##at_cmd_input", &mut state.at_input)
        .enter_returns_true(true)
        .hint("ATDT 1145141919 | ATI6 | AT&V | +++")
        .build();

    // Up / Down arrow command history recall when the AT input box is focused.
    if ui.is_item_active() && !state.at.history.is_empty() {
        if ui.is_key_pressed(imgui::Key::UpArrow) {
            let next_idx = match state.at_history_cursor {
                None => state.at.history.len() - 1,
                Some(0) => 0,
                Some(i) => i - 1,
            };
            state.at_history_cursor = Some(next_idx);
            state.at_input = state.at.history[next_idx].clone();
        } else if ui.is_key_pressed(imgui::Key::DownArrow) {
            match state.at_history_cursor {
                Some(i) if i + 1 < state.at.history.len() => {
                    state.at_history_cursor = Some(i + 1);
                    state.at_input = state.at.history[i + 1].clone();
                }
                Some(_) => {
                    state.at_history_cursor = None;
                    state.at_input.clear();
                }
                None => {}
            }
        }
    }

    ui.same_line();
    let clicked_send = ui.button_with_size("Send##at_send", [send_w, 0.0]);
    if (submitted || clicked_send) && !state.at_input.trim().is_empty() {
        let cmd = std::mem::take(&mut state.at_input);
        state.at_history_cursor = None;
        state.at.execute_line(&cmd, engine);
        state.at_scroll_to_bottom = true;
        state.at_refocus_input = true;
    }
}
