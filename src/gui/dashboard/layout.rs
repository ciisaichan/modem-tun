//! Dear ImGui DockBuilder layout presets and main menu bar.

use std::ffi::CString;

use imgui::{sys, Ui};

use crate::config::{ModemPreset, NodeRole};
use crate::engine::ModemEngine;
use crate::telemetry::{LinkState, TelemetrySnapshot};

use super::theme::{EL_CRIT, EL_HOT, EL_MUTED, EL_ORANGE};
use super::DashboardState;

// Dockable window title constants (shared between window creation and DockBuilder).
// Node A/B use Dear ImGui `###` persistent IDs so live topology/role title changes
// never break docked layout placement.
pub(super) const WIN_CONTROL: &str = "Control";
pub(super) const WIN_LEDS: &str = "Status LEDs";
pub(super) const WIN_OSC: &str = "Oscilloscope";
pub(super) const WIN_FFT: &str = "FFT Spectrum";
pub(super) const WIN_CONSTELLATION: &str = "Constellation";
pub(super) const WIN_NODE_A_LOOPBACK: &str = "Node A (Caller)###node_a";
pub(super) const WIN_NODE_A_CALLER: &str = "Local (Caller)###node_a";
pub(super) const WIN_NODE_A_ANSWERER: &str = "Local (Answerer)###node_a";
pub(super) const WIN_NODE_B: &str = "Node B (Answerer)###node_b";
pub(super) const WIN_PACKETS: &str = "Packets";
pub(super) const WIN_LOGS: &str = "Event Log";
pub(super) const WIN_AT_TERMINAL: &str = "AT Terminal";
pub(super) const WIN_CHANNEL_DIAG: &str = "Channel Diag";
pub(super) const WIN_HELP: &str = "Help";
pub(super) const WIN_ABOUT: &str = "About";

/// Persistent-ID Dear ImGui window title for Node A matching active topology and role.
pub(super) fn node_a_window_title(is_loopback: bool, role: NodeRole) -> &'static str {
    if is_loopback {
        WIN_NODE_A_LOOPBACK
    } else {
        match role {
            NodeRole::Caller => WIN_NODE_A_CALLER,
            NodeRole::Answerer => WIN_NODE_A_ANSWERER,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum LayoutPreset {
    DefaultInstrument,
    SignalAnalyzerFocus,
}

/// Programmatically construct a neat tiled dock layout using Dear ImGui's `DockBuilder`.
///
/// Always registers `WIN_NODE_B` placement below `WIN_NODE_A` (or tabbed in Signal Focus)
/// so switching `Node -> Loopback` live docks Node B cleanly without creating a floating window.
pub(super) fn build_dock_layout(dockspace_id: sys::ImGuiID, preset: LayoutPreset) {
    unsafe {
        let viewport = sys::igGetMainViewport();
        sys::igDockBuilderRemoveNode(dockspace_id);
        sys::igDockBuilderAddNode(dockspace_id, sys::ImGuiDockNodeFlags_DockSpace as i32);
        sys::igDockBuilderSetNodePos(dockspace_id, (*viewport).WorkPos);
        sys::igDockBuilderSetNodeSize(dockspace_id, (*viewport).WorkSize);

        match preset {
            LayoutPreset::DefaultInstrument => {
                // Top slim rack strip for Hardware LEDs (~6.8% height).
                let mut top_leds: sys::ImGuiID = 0;
                let mut rest: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    dockspace_id,
                    sys::ImGuiDir_Up,
                    0.068,
                    &mut top_leds,
                    &mut rest,
                );

                // Split remaining height into middle analyzer row (58%) and bottom telemetry/logs (42%).
                let mut mid_row: sys::ImGuiID = 0;
                let mut bot_row: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    rest,
                    sys::ImGuiDir_Up,
                    0.58,
                    &mut mid_row,
                    &mut bot_row,
                );

                // Middle row: Control (24%) | Oscilloscope (27%) | FFT (25%) | Constellation (24%).
                let mut col_ctrl: sys::ImGuiID = 0;
                let mut mid_signals: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    mid_row,
                    sys::ImGuiDir_Left,
                    0.24,
                    &mut col_ctrl,
                    &mut mid_signals,
                );

                let mut col_osc: sys::ImGuiID = 0;
                let mut mid_right: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    mid_signals,
                    sys::ImGuiDir_Left,
                    0.36,
                    &mut col_osc,
                    &mut mid_right,
                );

                let mut col_fft: sys::ImGuiID = 0;
                let mut col_const: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    mid_right,
                    sys::ImGuiDir_Left,
                    0.52,
                    &mut col_fft,
                    &mut col_const,
                );

                // Bottom row: Nodes column (29%) | Packet Inspector (42%) | Event Log (29%).
                let mut bot_nodes: sys::ImGuiID = 0;
                let mut bot_right: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    bot_row,
                    sys::ImGuiDir_Left,
                    0.29,
                    &mut bot_nodes,
                    &mut bot_right,
                );

                let mut bot_pkts: sys::ImGuiID = 0;
                let mut bot_logs: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    bot_right,
                    sys::ImGuiDir_Left,
                    0.60,
                    &mut bot_pkts,
                    &mut bot_logs,
                );

                dock_window(WIN_LEDS, top_leds);
                dock_window(WIN_CONTROL, col_ctrl);
                dock_window(WIN_OSC, col_osc);
                dock_window(WIN_CHANNEL_DIAG, col_fft);
                dock_window(WIN_FFT, col_fft);
                dock_window(WIN_CONSTELLATION, col_const);
                dock_window(WIN_PACKETS, bot_pkts);
                dock_window(WIN_AT_TERMINAL, bot_logs);
                dock_window(WIN_LOGS, bot_logs);

                let mut node_a_id: sys::ImGuiID = 0;
                let mut node_b_id: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    bot_nodes,
                    sys::ImGuiDir_Up,
                    0.50,
                    &mut node_a_id,
                    &mut node_b_id,
                );
                dock_window(WIN_NODE_A_LOOPBACK, node_a_id);
                dock_window(WIN_NODE_B, node_b_id);
            }

            LayoutPreset::SignalAnalyzerFocus => {
                // Left sidebar (Control + Nodes tabbed, 24%), Right large signal lab + bottom tabbed logs.
                let mut left_col: sys::ImGuiID = 0;
                let mut main_area: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    dockspace_id,
                    sys::ImGuiDir_Left,
                    0.25,
                    &mut left_col,
                    &mut main_area,
                );

                let mut left_top: sys::ImGuiID = 0;
                let mut left_bot: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    left_col,
                    sys::ImGuiDir_Up,
                    0.58,
                    &mut left_top,
                    &mut left_bot,
                );

                let mut top_leds: sys::ImGuiID = 0;
                let mut right_rest: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    main_area,
                    sys::ImGuiDir_Up,
                    0.068,
                    &mut top_leds,
                    &mut right_rest,
                );

                let mut sig_area: sys::ImGuiID = 0;
                let mut bot_tabs: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    right_rest,
                    sys::ImGuiDir_Up,
                    0.68,
                    &mut sig_area,
                    &mut bot_tabs,
                );

                let mut sig_left: sys::ImGuiID = 0;
                let mut sig_const: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    sig_area,
                    sys::ImGuiDir_Left,
                    0.62,
                    &mut sig_left,
                    &mut sig_const,
                );

                let mut sig_osc: sys::ImGuiID = 0;
                let mut sig_fft: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    sig_left,
                    sys::ImGuiDir_Up,
                    0.50,
                    &mut sig_osc,
                    &mut sig_fft,
                );

                dock_window(WIN_CONTROL, left_top);
                dock_window(WIN_NODE_A_LOOPBACK, left_bot);
                dock_window(WIN_NODE_B, left_bot);
                dock_window(WIN_LEDS, top_leds);
                dock_window(WIN_OSC, sig_osc);
                dock_window(WIN_CHANNEL_DIAG, sig_fft);
                dock_window(WIN_FFT, sig_fft);
                dock_window(WIN_CONSTELLATION, sig_const);
                dock_window(WIN_PACKETS, bot_tabs);
                dock_window(WIN_AT_TERMINAL, bot_tabs);
                dock_window(WIN_LOGS, bot_tabs);
            }
        }

        sys::igDockBuilderFinish(dockspace_id);
    }
}

unsafe fn dock_window(name: &str, node_id: sys::ImGuiID) {
    if let Ok(c_name) = CString::new(name) {
        sys::igDockBuilderDockWindow(c_name.as_ptr(), node_id);
    }
}

pub(super) fn render_main_menu_bar(
    ui: &Ui,
    engine: &mut ModemEngine,
    snap: &TelemetrySnapshot,
    state: &mut DashboardState,
) {
    ui.main_menu_bar(|| {
        let running = engine.is_running();

        ui.menu("Modem", || {
            if !running {
                if ui.menu_item("Dial & Connect") {
                    match engine.connect() {
                        Ok(()) => state.last_error_banner = None,
                        Err(e) => {
                            engine.telemetry.push_log(format!("Connect failed: {}", e));
                            state.last_error_banner = Some(e);
                        }
                    }
                }
            } else if ui.menu_item("Hang Up") {
                engine.hang_up();
                state.last_error_banner = None;
            }
            ui.separator();
            if ui.menu_item("Redial (Live Handshake)") {
                if let Err(e) = engine.redial() {
                    state.last_error_banner = Some(e);
                }
            }
            if ui.menu_item("Send Single Test Frame") {
                engine.send_test_frame(false);
            }
            if ui.menu_item("Send Constellation Burst x4") {
                engine.send_constellation_burst();
            }
        });

        ui.menu("Windows", || {
            ui.checkbox(WIN_CONTROL, &mut state.show_control);
            ui.checkbox(WIN_LEDS, &mut state.show_leds);
            ui.separator();
            ui.checkbox(WIN_OSC, &mut state.show_osc);
            ui.checkbox(WIN_FFT, &mut state.show_fft);
            ui.checkbox(WIN_CHANNEL_DIAG, &mut state.show_channel_diag);
            ui.checkbox(WIN_CONSTELLATION, &mut state.show_constellation);
            ui.separator();
            let node_a_title = node_a_window_title(engine.config.is_loopback, engine.config.node_role);
            ui.checkbox(node_a_title, &mut state.show_node_a);
            if snap.node_b.is_some() {
                ui.checkbox(WIN_NODE_B, &mut state.show_node_b);
            }
            ui.separator();
            ui.checkbox(WIN_PACKETS, &mut state.show_packets);
            ui.checkbox(WIN_AT_TERMINAL, &mut state.show_at_terminal);
            ui.checkbox(WIN_LOGS, &mut state.show_logs);
            ui.separator();
            if ui.menu_item("Show All Windows") {
                state.show_control = true;
                state.show_leds = true;
                state.show_osc = true;
                state.show_fft = true;
                state.show_constellation = true;
                state.show_node_a = true;
                state.show_node_b = snap.node_b.is_some();
                state.show_packets = true;
                state.show_at_terminal = true;
                state.show_channel_diag = true;
                state.show_logs = true;
            }
        });

        ui.menu("Layout", || {
            if ui.menu_item("Default Layout") {
                state.pending_layout_reset = Some(LayoutPreset::DefaultInstrument);
            }
            if ui.menu_item("Signal Focus Layout") {
                state.pending_layout_reset = Some(LayoutPreset::SignalAnalyzerFocus);
            }
        });

        ui.menu("Help", || {
            ui.checkbox("Usage & Commands", &mut state.show_help);
            ui.separator();
            ui.checkbox("About MODEM-TUN", &mut state.show_about);
        });

        ui.separator();
        ui.text_colored(EL_HOT, "MODEM-TUN");
        ui.same_line();
        ui.text_colored(EL_MUTED, "IP-over-Audio");
        ui.same_line();
        ui.text_colored(EL_MUTED, "|");
        ui.same_line();

        let state_col = match snap.link_state {
            LinkState::Idle => EL_MUTED,
            LinkState::WaitingForCall | LinkState::Handshaking => EL_ORANGE,
            LinkState::Online => EL_HOT,
            LinkState::NoCarrier => EL_CRIT,
        };
        let pill = if !snap.handshake_stage.is_empty()
            && matches!(
                snap.link_state,
                LinkState::Handshaking | LinkState::WaitingForCall
            ) {
            format!("[{}: {}]", snap.link_state.label(), snap.handshake_stage)
        } else {
            format!("[{}]", snap.link_state.label())
        };
        ui.text_colored(state_col, pill);
        ui.same_line();
        let rate_str = if engine.config.preset == ModemPreset::Vx2HyperOfdm {
            if let Some(prof) = snap.negotiated_vx2_profile {
                format!(" {}", prof.label())
            } else {
                format!(" {} bps [VX2]", engine.config.preset.bitrate_bps())
            }
        } else if engine.config.preset == ModemPreset::Vx1HyperBand {
            if let Some(tier) = snap.negotiated_vx1_tier {
                format!(" {} bps [{}]", tier.bitrate_bps(), tier.code())
            } else {
                format!(" {} bps [VX1]", engine.config.preset.bitrate_bps())
            }
        } else {
            format!(" {} bps", engine.config.preset.bitrate_bps())
        };
        ui.text_colored(
            EL_MUTED,
            format!("{} | {}", rate_str, snap.active_backend),
        );
        if snap.tx_underruns > 0 || snap.rx_overruns > 0 {
            ui.same_line();
            ui.text_colored(EL_MUTED, "|");
            ui.same_line();
            ui.text_colored(
                EL_ORANGE,
                format!("XRUN: {}/{}", snap.tx_underruns, snap.rx_overruns),
            );
            if ui.is_item_hovered() {
                ui.tooltip_text(format!(
                    "Audio buffer XRUNs — TX underruns: {}, RX overruns: {}",
                    snap.tx_underruns, snap.rx_overruns
                ));
            }
        }
    });
}
