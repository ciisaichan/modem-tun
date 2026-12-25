//! Modular Dear ImGui Docking cockpit styled after a retro 585nm Amber Electroluminescent
//! (EL) flat-panel instrument display.
//!
//! Every functional area is an independent dockable window that can be freely moved, resized,
//! split-tiled, or merged into tab groups inside the main viewport dockspace.

use std::ffi::CString;
use std::ptr::null;
use std::time::Instant;

use imgui::{sys, TableColumnFlags, TableFlags, Ui};

use crate::at::{AtLineKind, AtMode, AtProcessor};
use crate::config::{DuplexMode, HandshakeStyle, ModemPreset};
use crate::dsp::handshake::DIAL_NUMBER;
use crate::dsp::modem::ModemVisualSpec;
use crate::dsp::SAMPLE_RATE;
use crate::engine::ModemEngine;
use crate::telemetry::{ConstellationPoint, LinkState, NodeTelemetry, TelemetrySnapshot};

// ============================================================================
// 585nm ZnS:Mn Amber Electroluminescent (EL) Phosphor Palette
// ============================================================================
const EL_BG_GLASS: [f32; 4] = [0.026, 0.017, 0.004, 1.0];
const EL_GRID: [f32; 4] = [0.28, 0.18, 0.03, 0.55];
const EL_AXIS: [f32; 4] = [0.56, 0.37, 0.06, 0.85];
const EL_BRIGHT: [f32; 4] = [1.00, 0.76, 0.10, 1.0]; // Primary luminous amber-yellow (#FFC21A)
const EL_HOT: [f32; 4] = [1.00, 0.91, 0.48, 1.0]; // Hot phosphor highlight (#FFE87A)
const EL_ORANGE: [f32; 4] = [0.96, 0.47, 0.07, 1.0]; // Secondary warm amber-orange (#F57812)
const EL_MID: [f32; 4] = [0.80, 0.52, 0.05, 1.0]; // Medium phosphor amber
const EL_MUTED: [f32; 4] = [0.54, 0.36, 0.07, 1.0]; // Dim glass / secondary labels
const EL_CRIT: [f32; 4] = [1.00, 0.28, 0.08, 1.0]; // Scorching orange-red fault/error

// Dockable window title constants (shared between window creation and DockBuilder).
const WIN_CONTROL: &str = "Control";
const WIN_LEDS: &str = "Status LEDs";
const WIN_OSC: &str = "Oscilloscope";
const WIN_FFT: &str = "FFT Spectrum";
const WIN_CONSTELLATION: &str = "Constellation";
const WIN_NODE_A: &str = "Node A (Caller)";
const WIN_NODE_B: &str = "Node B (Answerer)";
const WIN_PACKETS: &str = "Packets";
const WIN_LOGS: &str = "Event Log";
const WIN_AT_TERMINAL: &str = "AT Terminal";
const WIN_CHANNEL_DIAG: &str = "Channel Diag";
const WIN_HELP: &str = "Help";
const WIN_ABOUT: &str = "About";

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ConstellationSource {
    NodeBRx,
    NodeARx,
    Both,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum LayoutPreset {
    DefaultInstrument,
    SignalAnalyzerFocus,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TriggerSlope {
    Rising,
    Falling,
}

/// Persistent interactive UI state across frames, including window open flags and dock triggers.
pub struct DashboardState {
    pub constellation_source: ConstellationSource,
    pub constellation_color_by_symbol: bool,
    pub fft_voiceband_zoom: bool,
    pub osc_auto_trigger: bool,
    pub osc_trigger_slope: TriggerSlope,
    pub osc_trigger_level: f32,
    pub auto_scroll_logs: bool,
    pub auto_scroll_packets: bool,
    pub last_error_banner: Option<String>,
    pub layout_initialized: bool,
    pub pending_layout_reset: Option<LayoutPreset>,
    // Sub-window visibility toggles (accessible from the "Windows" menu and close buttons).
    pub show_control: bool,
    pub show_leds: bool,
    pub show_osc: bool,
    pub show_fft: bool,
    pub show_constellation: bool,
    pub show_node_a: bool,
    pub show_node_b: bool,
    pub show_packets: bool,
    pub show_logs: bool,
    pub show_at_terminal: bool,
    pub show_channel_diag: bool,
    pub diag_show_node_b: bool,
    pub show_help: bool,
    pub show_about: bool,
    pub copied_hint: Option<(&'static str, Instant)>,
    // Hayes / V.250 AT command terminal state.
    pub at: AtProcessor,
    pub at_input: String,
    pub at_history_cursor: Option<usize>,
    pub at_scroll_to_bottom: bool,
    pub at_refocus_input: bool,
}

impl Default for DashboardState {
    fn default() -> Self {
        Self {
            constellation_source: ConstellationSource::Both,
            constellation_color_by_symbol: false,
            fft_voiceband_zoom: true,
            osc_auto_trigger: true,
            osc_trigger_slope: TriggerSlope::Rising,
            osc_trigger_level: 0.0,
            auto_scroll_logs: true,
            auto_scroll_packets: true,
            last_error_banner: None,
            layout_initialized: false,
            pending_layout_reset: None,
            show_control: true,
            show_leds: true,
            show_osc: true,
            show_fft: true,
            show_constellation: true,
            show_node_a: true,
            show_node_b: true,
            show_packets: true,
            show_logs: true,
            show_at_terminal: true,
            show_channel_diag: true,
            diag_show_node_b: false,
            show_help: false,
            show_about: false,
            copied_hint: None,
            at: AtProcessor::new(DIAL_NUMBER, false, 0.18),
            at_input: String::with_capacity(128),
            at_history_cursor: None,
            at_scroll_to_bottom: true,
            at_refocus_input: false,
        }
    }
}

/// Apply an authentic 1980s Amber Electroluminescent (EL) flat-panel pixel theme to Dear ImGui.
///
/// Disables line/fill anti-aliasing and all corner rounding so every border, widget, LED,
/// and plot matches ImGui's crisp bitmap font aesthetic.
pub fn apply_el_amber_theme(style: &mut imgui::Style) {
    // Pure pixel-sharp 90-degree corners, zero rounding, and zero anti-aliasing.
    style.window_rounding = 0.0;
    style.child_rounding = 0.0;
    style.popup_rounding = 0.0;
    style.frame_rounding = 0.0;
    style.scrollbar_rounding = 0.0;
    style.grab_rounding = 0.0;
    style.tab_rounding = 0.0;

    style.window_border_size = 1.0;
    style.child_border_size = 1.0;
    style.popup_border_size = 1.0;
    style.frame_border_size = 1.0;
    style.tab_border_size = 1.0;

    style.anti_aliased_lines = false;
    style.anti_aliased_lines_use_tex = false;
    style.anti_aliased_fill = false;

    style.window_padding = [6.0, 6.0];
    style.frame_padding = [6.0, 3.0];
    style.item_spacing = [6.0, 4.0];

    use imgui::StyleColor::*;
    style[Text] = EL_BRIGHT;
    style[TextDisabled] = EL_MUTED;
    style[WindowBg] = [0.036, 0.024, 0.005, 1.0];
    style[ChildBg] = [0.044, 0.029, 0.006, 1.0];
    style[PopupBg] = [0.052, 0.035, 0.008, 0.98];
    style[Border] = [0.46, 0.30, 0.05, 0.85];
    style[BorderShadow] = [0.0, 0.0, 0.0, 0.0];

    style[FrameBg] = [0.10, 0.066, 0.012, 1.0];
    style[FrameBgHovered] = [0.18, 0.12, 0.022, 1.0];
    style[FrameBgActive] = [0.26, 0.17, 0.030, 1.0];

    style[TitleBg] = [0.07, 0.045, 0.009, 1.0];
    style[TitleBgActive] = [0.16, 0.105, 0.018, 1.0];
    style[TitleBgCollapsed] = [0.05, 0.032, 0.006, 0.90];
    style[MenuBarBg] = [0.06, 0.040, 0.008, 1.0];

    style[ScrollbarBg] = [0.03, 0.02, 0.004, 1.0];
    style[ScrollbarGrab] = [0.36, 0.24, 0.04, 1.0];
    style[ScrollbarGrabHovered] = [0.58, 0.39, 0.06, 1.0];
    style[ScrollbarGrabActive] = EL_BRIGHT;

    style[CheckMark] = EL_HOT;
    style[SliderGrab] = [0.42, 0.27, 0.04, 1.0];
    style[SliderGrabActive] = [0.58, 0.38, 0.06, 1.0];

    style[Button] = [0.15, 0.098, 0.018, 1.0];
    style[ButtonHovered] = [0.27, 0.18, 0.030, 1.0];
    style[ButtonActive] = [0.40, 0.26, 0.042, 1.0];

    style[Header] = [0.20, 0.13, 0.022, 0.90];
    style[HeaderHovered] = [0.32, 0.21, 0.036, 0.95];
    style[HeaderActive] = [0.44, 0.29, 0.048, 1.0];

    style[Separator] = [0.38, 0.25, 0.04, 0.80];
    style[SeparatorHovered] = EL_BRIGHT;
    style[SeparatorActive] = EL_HOT;

    style[ResizeGrip] = [0.42, 0.28, 0.04, 0.55];
    style[ResizeGripHovered] = EL_BRIGHT;
    style[ResizeGripActive] = EL_HOT;

    style[Tab] = [0.09, 0.06, 0.012, 1.0];
    style[TabHovered] = [0.26, 0.17, 0.028, 1.0];
    style[TabActive] = [0.20, 0.135, 0.022, 1.0];
    style[TabUnfocused] = [0.07, 0.045, 0.009, 1.0];
    style[TabUnfocusedActive] = [0.14, 0.092, 0.016, 1.0];

    style[DockingPreview] = [1.00, 0.72, 0.08, 0.55];
    style[DockingEmptyBg] = [0.020, 0.013, 0.003, 1.0];

    style[PlotLines] = EL_BRIGHT;
    style[PlotLinesHovered] = EL_HOT;
    style[PlotHistogram] = EL_ORANGE;
    style[PlotHistogramHovered] = EL_HOT;

    style[TableHeaderBg] = [0.13, 0.086, 0.016, 1.0];
    style[TableBorderStrong] = [0.42, 0.28, 0.05, 0.90];
    style[TableBorderLight] = [0.24, 0.16, 0.03, 0.75];
    style[TableRowBg] = [0.032, 0.021, 0.005, 1.0];
    style[TableRowBgAlt] = [0.052, 0.034, 0.008, 1.0];

    style[TextSelectedBg] = [0.65, 0.44, 0.06, 0.45];
    style[NavHighlight] = EL_HOT;
}

/// Render the dockspace host, main menu bar, and all modular dockable windows.
pub fn render_dashboard(ui: &Ui, engine: &mut ModemEngine, state: &mut DashboardState) {
    let snap = engine.telemetry.snapshot();
    let prev_at_lines = state.at.lines.len();
    state.at.sync_link_state(engine, &snap);
    if state.at.lines.len() != prev_at_lines {
        state.at_scroll_to_bottom = true;
    }

    // 1. Main menu bar at top of viewport.
    render_main_menu_bar(ui, engine, &snap, state);

    // 2. Full-viewport DockSpace allowing arbitrary dragging, splitting, tiling, and tabbing.
    let dockspace_id = unsafe {
        sys::igDockSpaceOverViewport(
            sys::igGetMainViewport(),
            sys::ImGuiDockNodeFlags_None as i32,
            null(),
        )
    };

    // Build initial tiled layout on first launch (when no ini existed) or when user resets layout.
    if !state.layout_initialized {
        state.layout_initialized = true;
        build_dock_layout(dockspace_id, LayoutPreset::DefaultInstrument, snap.node_b.is_some());
    } else if let Some(preset) = state.pending_layout_reset.take() {
        state.show_control = true;
        state.show_leds = true;
        state.show_osc = true;
        state.show_fft = true;
        state.show_constellation = true;
        state.show_node_a = true;
        state.show_node_b = true;
        state.show_packets = true;
        state.show_logs = true;
        state.show_at_terminal = true;
        state.show_channel_diag = true;
        build_dock_layout(dockspace_id, preset, snap.node_b.is_some());
    }

    // 3. Render every modular component as its own dockable Dear ImGui window.
    if state.show_leds {
        let mut open = state.show_leds;
        ui.window(WIN_LEDS).opened(&mut open).build(|| {
            render_led_strip_content(ui, &snap);
        });
        state.show_leds = open;
    }

    if state.show_control {
        let mut open = state.show_control;
        ui.window(WIN_CONTROL).opened(&mut open).build(|| {
            render_controls_content(ui, engine, &snap, state);
        });
        state.show_control = open;
    }

    if state.show_osc {
        let mut open = state.show_osc;
        ui.window(WIN_OSC).opened(&mut open).build(|| {
            render_oscilloscope_content(ui, &snap, state);
        });
        state.show_osc = open;
    }

    if state.show_fft {
        let mut open = state.show_fft;
        ui.window(WIN_FFT).opened(&mut open).build(|| {
            render_fft_content(ui, engine, &snap, state);
        });
        state.show_fft = open;
    }

    if state.show_constellation {
        let mut open = state.show_constellation;
        ui.window(WIN_CONSTELLATION).opened(&mut open).build(|| {
            render_constellation_content(ui, engine, &snap, state);
        });
        state.show_constellation = open;
    }

    if state.show_node_a {
        let mut open = state.show_node_a;
        ui.window(WIN_NODE_A).opened(&mut open).build(|| {
            render_node_content(ui, &snap.node_a, EL_BRIGHT);
        });
        state.show_node_a = open;
    }

    if let Some(ref nb) = snap.node_b {
        if state.show_node_b {
            let mut open = state.show_node_b;
            ui.window(WIN_NODE_B).opened(&mut open).build(|| {
                render_node_content(ui, nb, EL_ORANGE);
            });
            state.show_node_b = open;
        }
    }

    if state.show_packets {
        let mut open = state.show_packets;
        ui.window(WIN_PACKETS).opened(&mut open).build(|| {
            render_packets_content(ui, engine, &snap, state);
        });
        state.show_packets = open;
    }

    if state.show_logs {
        let mut open = state.show_logs;
        ui.window(WIN_LOGS).opened(&mut open).build(|| {
            render_logs_content(ui, engine, &snap, state);
        });
        state.show_logs = open;
    }

    if state.show_at_terminal {
        let mut open = state.show_at_terminal;
        ui.window(WIN_AT_TERMINAL)
            .size([480.0, 280.0], imgui::Condition::FirstUseEver)
            .opened(&mut open)
            .build(|| {
                render_at_terminal_content(ui, engine, state);
            });
        state.show_at_terminal = open;
    }

    if state.show_channel_diag {
        let mut open = state.show_channel_diag;
        ui.window(WIN_CHANNEL_DIAG)
            .size([480.0, 320.0], imgui::Condition::FirstUseEver)
            .opened(&mut open)
            .build(|| {
                render_channel_diag_content(ui, engine, &snap, state);
            });
        state.show_channel_diag = open;
    }

    if state.show_help {
        let mut open = state.show_help;
        ui.window(WIN_HELP)
            .size([650.0, 520.0], imgui::Condition::FirstUseEver)
            .opened(&mut open)
            .build(|| {
                render_help_content(ui, engine, state);
            });
        state.show_help = open;
    }

    if state.show_about {
        let mut open = state.show_about;
        let mut close_clicked = false;
        ui.window(WIN_ABOUT)
            .size([560.0, 355.0], imgui::Condition::FirstUseEver)
            .opened(&mut open)
            .build(|| {
                render_about_content(ui, &mut close_clicked);
            });
        state.show_about = open && !close_clicked;
    }
}

/// Programmatically construct a neat tiled dock layout using Dear ImGui's `DockBuilder`.
fn build_dock_layout(dockspace_id: sys::ImGuiID, preset: LayoutPreset, has_node_b: bool) {
    unsafe {
        let viewport = sys::igGetMainViewport();
        sys::igDockBuilderRemoveNode(dockspace_id);
        sys::igDockBuilderAddNode(dockspace_id, sys::ImGuiDockNodeFlags_DockSpace as i32);
        sys::igDockBuilderSetNodePos(dockspace_id, (*viewport).WorkPos);
        sys::igDockBuilderSetNodeSize(dockspace_id, (*viewport).WorkSize);

        match preset {
            LayoutPreset::DefaultInstrument => {
                // Top slim rack strip for Hardware LEDs (~8% height).
                let mut top_leds: sys::ImGuiID = 0;
                let mut rest: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    dockspace_id,
                    sys::ImGuiDir_Up,
                    0.09,
                    &mut top_leds,
                    &mut rest,
                );

                // Split remaining height into middle analyzer row (57%) and bottom telemetry/logs (43%).
                let mut mid_row: sys::ImGuiID = 0;
                let mut bot_row: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    rest,
                    sys::ImGuiDir_Up,
                    0.57,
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

                // Bottom row: Nodes column (34%) | Packet Inspector (38%) | Event Log (28%).
                let mut bot_nodes: sys::ImGuiID = 0;
                let mut bot_right: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    bot_row,
                    sys::ImGuiDir_Left,
                    0.34,
                    &mut bot_nodes,
                    &mut bot_right,
                );

                let mut bot_pkts: sys::ImGuiID = 0;
                let mut bot_logs: sys::ImGuiID = 0;
                sys::igDockBuilderSplitNode(
                    bot_right,
                    sys::ImGuiDir_Left,
                    0.58,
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

                if has_node_b {
                    let mut node_a_id: sys::ImGuiID = 0;
                    let mut node_b_id: sys::ImGuiID = 0;
                    sys::igDockBuilderSplitNode(
                        bot_nodes,
                        sys::ImGuiDir_Up,
                        0.50,
                        &mut node_a_id,
                        &mut node_b_id,
                    );
                    dock_window(WIN_NODE_A, node_a_id);
                    dock_window(WIN_NODE_B, node_b_id);
                } else {
                    dock_window(WIN_NODE_A, bot_nodes);
                }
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
                    0.09,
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
                dock_window(WIN_NODE_A, left_bot);
                if has_node_b {
                    dock_window(WIN_NODE_B, left_bot);
                }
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

fn render_main_menu_bar(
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
            ui.checkbox(WIN_NODE_A, &mut state.show_node_a);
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
                state.show_node_b = true;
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
    });
}

fn render_controls_content(
    ui: &Ui,
    engine: &mut ModemEngine,
    _snap: &TelemetrySnapshot,
    state: &mut DashboardState,
) {
    let running = engine.is_running();
    let avail_w = ui.content_region_avail()[0];

    if let Some(ref err) = state.last_error_banner {
        ui.text_colored(EL_CRIT, format!("ERROR: {}", err));
        ui.separator();
    }

    // Primary Dial / Hang Up button spanning full control panel width.
    if !running {
        let _btn = ui.push_style_color(imgui::StyleColor::Button, [0.34, 0.23, 0.03, 1.0]);
        let _hov = ui.push_style_color(imgui::StyleColor::ButtonHovered, [0.50, 0.34, 0.05, 1.0]);
        let _txt = ui.push_style_color(imgui::StyleColor::Text, EL_HOT);
        if ui.button_with_size("DIAL / CONNECT", [avail_w, 26.0]) {
            match engine.connect() {
                Ok(()) => state.last_error_banner = None,
                Err(e) => {
                    engine.telemetry.push_log(format!("Connect failed: {}", e));
                    state.last_error_banner = Some(e);
                }
            }
        }
    } else {
        let _btn = ui.push_style_color(imgui::StyleColor::Button, [0.46, 0.11, 0.03, 1.0]);
        let _hov = ui.push_style_color(imgui::StyleColor::ButtonHovered, [0.64, 0.16, 0.04, 1.0]);
        let _txt = ui.push_style_color(imgui::StyleColor::Text, EL_HOT);
        if ui.button_with_size("HANG UP", [avail_w, 26.0]) {
            engine.hang_up();
            state.last_error_banner = None;
        }
    }

    let third_w = ((avail_w - 12.0) / 3.0).max(52.0);
    if ui.button_with_size("Test", [third_w, 0.0]) {
        engine.send_test_frame(false);
    }
    ui.same_line();
    if ui.button_with_size("Burst x4", [third_w, 0.0]) {
        engine.send_constellation_burst();
    }
    ui.same_line();
    if ui.button_with_size("Redial", [avail_w - third_w * 2.0 - 12.0, 0.0]) {
        if let Err(e) = engine.redial() {
            state.last_error_banner = Some(e);
        }
    }

    ui.separator();
    ui.text_colored(EL_HOT, "MODEM");

    // Modulation Preset selector.
    ui.text_colored(EL_MUTED, "Preset");
    ui.set_next_item_width(-1.0);
    if let Some(_cb) = ui.begin_combo("##preset", engine.config.preset.label()) {
        for preset in ModemPreset::ALL {
            let selected = preset == engine.config.preset;
            if ui.selectable_config(preset.label()).selected(selected).build() && !selected {
                engine.config.preset = preset;
                let normalized_duplex = engine.config.duplex.normalize_for_preset(preset);
                if normalized_duplex != engine.config.duplex {
                    engine.config.duplex = normalized_duplex;
                    engine.telemetry.push_log(format!(
                        "Duplex auto-switched to {} for {}",
                        normalized_duplex.label(),
                        preset.label()
                    ));
                }
                // Auto-switch FFT span so V.X1 / V.X2 wideband spectrum is immediately visible.
                state.fft_voiceband_zoom = !preset.is_wideband();
                engine.telemetry.set_negotiated_vx1_tier(None);
                engine.telemetry.set_negotiated_vx2_profile(None);
                engine.telemetry.clear_constellations();
                engine
                    .telemetry
                    .push_log(format!("Preset: {}", preset.label()));
                if running {
                    if let Err(e) = engine.connect() {
                        state.last_error_banner = Some(e);
                    }
                }
            }
        }
    }

    // Duplex Mode selector.
    ui.text_colored(EL_MUTED, "Duplex");
    ui.set_next_item_width(-1.0);
    if let Some(_cb) = ui.begin_combo("##duplex", engine.config.duplex.label()) {
        for mode in DuplexMode::ALL {
            if !mode.is_supported_for(engine.config.preset) {
                continue;
            }
            let selected = mode == engine.config.duplex;
            if ui.selectable_config(mode.label()).selected(selected).build() && !selected {
                engine.config.duplex = mode;
                engine.telemetry.clear_constellations();
                engine
                    .telemetry
                    .push_log(format!("Duplex: {}", mode.label()));
                if running {
                    if let Err(e) = engine.connect() {
                        state.last_error_banner = Some(e);
                    }
                }
            }
        }
    }

    // Audio Output (TX / Speaker) & Input (RX / Mic) or Virtual Wire selectors.
    ui.text_colored(EL_MUTED, "Audio Out (TX)");
    let auto_out_lbl = if engine.config.is_loopback {
        "Auto (Virtual Cable)"
    } else {
        "Auto (Default Speaker)"
    };
    let current_out_label = if engine.config.virtual_wire {
        "Virtual Wire".to_string()
    } else if let Some(ref d) = engine.config.preferred_output_device {
        d.clone()
    } else {
        auto_out_lbl.to_string()
    };
    let refresh_w = 48.0;
    ui.set_next_item_width((avail_w - refresh_w - 6.0).max(80.0));
    if let Some(_cb) = ui.begin_combo("##audio_out", &current_out_label) {
        if ui
            .selectable_config("Virtual Wire (Simulator)")
            .selected(engine.config.virtual_wire)
            .build()
        {
            engine.config.virtual_wire = true;
            if running {
                let _ = engine.connect();
            }
        }
        if ui
            .selectable_config(auto_out_lbl)
            .selected(!engine.config.virtual_wire && engine.config.preferred_output_device.is_none())
            .build()
        {
            engine.config.virtual_wire = false;
            engine.config.preferred_output_device = None;
            if running {
                if let Err(e) = engine.connect() {
                    state.last_error_banner = Some(e);
                }
            }
        }
        let dev_names: Vec<String> = engine.devices.output_devices.clone();
        for name in dev_names {
            let is_sel = !engine.config.virtual_wire
                && engine.config.preferred_output_device.as_deref() == Some(name.as_str());
            if ui.selectable_config(&name).selected(is_sel).build() {
                engine.config.virtual_wire = false;
                engine.config.preferred_output_device = Some(name);
                if running {
                    if let Err(e) = engine.connect() {
                        state.last_error_banner = Some(e);
                    }
                }
            }
        }
    }
    ui.same_line();
    if ui.button_with_size("Scan", [refresh_w, 0.0]) {
        engine.refresh_devices();
    }

    if !engine.config.virtual_wire {
        ui.text_colored(EL_MUTED, "Audio In (RX / Mic)");
        let auto_in_lbl = if engine.config.is_loopback {
            "Auto (Match Output)"
        } else {
            "Auto (Default Mic)"
        };
        let current_in_label = engine
            .config
            .preferred_input_device
            .as_deref()
            .unwrap_or(auto_in_lbl);
        ui.set_next_item_width(-1.0);
        if let Some(_cb) = ui.begin_combo("##audio_in", current_in_label) {
            if ui
                .selectable_config(auto_in_lbl)
                .selected(engine.config.preferred_input_device.is_none())
                .build()
            {
                engine.config.preferred_input_device = None;
                if running {
                    if let Err(e) = engine.connect() {
                        state.last_error_banner = Some(e);
                    }
                }
            }
            let in_names: Vec<String> = engine.devices.input_devices.clone();
            for name in in_names {
                let is_sel = engine.config.preferred_input_device.as_deref() == Some(name.as_str());
                if ui.selectable_config(&name).selected(is_sel).build() {
                    engine.config.preferred_input_device = Some(name);
                    if running {
                        if let Err(e) = engine.connect() {
                            state.last_error_banner = Some(e);
                        }
                    }
                }
            }
        }
    }

    // Live RX Input Level VU Meter (dBFS) + Mic Gain / Soft AGC for acoustic speaker+mic tuning.
    let rx_rms = engine
        .audio_params
        .get_rx_rms(0)
        .max(engine.audio_params.get_rx_rms(1));
    let rx_db = if rx_rms > 1e-4 {
        (20.0 * rx_rms.log10()).clamp(-48.0, 0.0)
    } else {
        -48.0
    };
    draw_rx_vu_meter(ui, avail_w, rx_db);

    let mut rx_gain = engine.audio_params.get_rx_gain();
    let agc_w = 56.0;
    ui.set_next_item_width((avail_w - agc_w - 6.0).max(80.0));
    if ui
        .slider_config("##rx_gain", 0.25, 8.0)
        .display_format("RX Gain: %.2fx")
        .build(&mut rx_gain)
    {
        engine.config.rx_gain = rx_gain;
        engine.audio_params.set_rx_gain(rx_gain);
    }
    ui.same_line();
    let mut rx_agc = engine.audio_params.get_rx_agc();
    if ui.checkbox("AGC##rxagc", &mut rx_agc) {
        engine.config.rx_agc = rx_agc;
        engine.audio_params.set_rx_agc(rx_agc);
    }

    if engine.config.duplex == DuplexMode::HalfDuplexMono {
        let mut blank_ms = engine.audio_params.get_echo_blank_ms() as i32;
        ui.set_next_item_width(-1.0);
        if ui
            .slider_config("##echo_blank", 50, 600)
            .display_format("Echo Blank: %d ms")
            .build(&mut blank_ms)
        {
            let v = blank_ms.clamp(50, 600) as u32;
            engine.config.echo_blank_ms = v;
            engine.audio_params.set_echo_blank_ms(v);
        }
    }

    if engine.config.virtual_wire {
        let mut snr = engine.audio_params.get_snr_db();
        let fmt = if snr >= 50.0 {
            "SNR: Clean"
        } else {
            "SNR: %.1f dB"
        };
        ui.set_next_item_width(-1.0);
        if ui
            .slider_config("##snr_slider", 0.0, 55.0)
            .display_format(fmt)
            .build(&mut snr)
        {
            engine.config.snr_db = snr;
            engine.audio_params.set_snr_db(snr);
        }

        let mut pstn = engine.audio_params.get_pstn_filter();
        if ui.checkbox("PSTN 300-3400 Hz Filter", &mut pstn) {
            engine.config.pstn_filter = pstn;
            engine.audio_params.set_pstn_filter(pstn);
        }

        if engine.config.duplex.is_mono() {
            let mut room_echo = engine.audio_params.get_room_echo_enabled();
            if ui.checkbox("Room Echo Sim", &mut room_echo) {
                engine.audio_params.set_room_echo_enabled(room_echo);
            }
            if room_echo {
                ui.same_line();
                let mut d_ms = engine.audio_params.get_room_echo_delay_ms() as i32;
                ui.set_next_item_width(-1.0);
                if ui
                    .slider_config("##room_dly", 0, 60)
                    .display_format("%d ms")
                    .build(&mut d_ms)
                {
                    engine.audio_params.set_room_echo_delay_ms(d_ms.clamp(0, 60) as u32);
                }
            }
        }
    }

    ui.separator();
    ui.text_colored(EL_HOT, "OPTIONS");

    let mut mon_on = engine.audio_params.get_monitor_enabled();
    if ui.checkbox("Monitor", &mut mon_on) {
        engine.config.monitor_enabled = mon_on;
        engine.audio_params.set_monitor_enabled(mon_on);
    }
    ui.same_line();
    let mut filt = engine
        .filter_multicast
        .load(std::sync::atomic::Ordering::Relaxed);
    if ui.checkbox("Filter Mcast", &mut filt) {
        engine.config.filter_multicast = filt;
        engine
            .filter_multicast
            .store(filt, std::sync::atomic::Ordering::Relaxed);
    }

    let mut mon_vol = engine.audio_params.get_monitor_volume() * 100.0;
    ui.set_next_item_width(-1.0);
    if ui
        .slider_config("##mon_vol", 0.0, 100.0)
        .display_format("Monitor Vol: %.0f%%")
        .build(&mut mon_vol)
    {
        engine.config.monitor_volume = mon_vol / 100.0;
        engine.audio_params.set_monitor_volume(mon_vol / 100.0);
    }

    // Handshake Protocol Style selector.
    ui.text_colored(EL_MUTED, "Handshake");
    ui.set_next_item_width(-1.0);
    if let Some(_cb) = ui.begin_combo("##hs_style", engine.config.handshake_style.label()) {
        for style in HandshakeStyle::ALL {
            let selected = style == engine.config.handshake_style;
            if ui.selectable_config(style.label()).selected(selected).build() && !selected {
                engine.config.handshake_style = style;
                engine
                    .telemetry
                    .push_log(format!("Handshake style: {}", style.label()));
            }
        }
    }

    // Authentic ITU-T V.42 LAPM Error Control & V.42bis Compression toggles (synced with AT&Q / AT%C).
    let mut v42 = engine.config.v42_enabled;
    if ui.checkbox("V.42 ARQ", &mut v42) {
        engine.config.v42_enabled = v42;
        engine
            .telemetry
            .set_v42_mode(engine.config.v42_enabled, engine.config.v42bis_enabled);
        engine.telemetry.push_log(format!(
            "V.42 LAPM ARQ: {} (takes effect on connect)",
            if v42 { "ON (&Q5)" } else { "OFF (&Q0)" }
        ));
    }
    ui.same_line();
    let _dis = ui.begin_disabled(!engine.config.v42_enabled);
    let mut v42bis = engine.config.v42bis_enabled;
    if ui.checkbox("V.42bis", &mut v42bis) {
        engine.config.v42bis_enabled = v42bis;
        engine
            .telemetry
            .set_v42_mode(engine.config.v42_enabled, engine.config.v42bis_enabled);
        engine.telemetry.push_log(format!(
            "V.42bis Compression: {}",
            if v42bis { "ON (%C1)" } else { "OFF (%C0)" }
        ));
    }
    drop(_dis);

    // Editable DTMF dial number (synced live with ATDT <number>) + Dry-Run toggle.
    ui.text_colored(EL_MUTED, "Dial#");
    ui.same_line();
    let dial_w = if !running {
        (ui.content_region_avail()[0] - 88.0).max(70.0)
    } else {
        -1.0
    };
    ui.set_next_item_width(dial_w);
    if ui
        .input_text("##dial_num", &mut engine.config.dial_number)
        .chars_decimal(false)
        .build()
    {
        engine
            .config
            .dial_number
            .retain(|c| c.is_ascii_digit() || c == '*' || c == '#');
        if !engine.config.dial_number.is_empty() {
            state.at.last_dialed = engine.config.dial_number.clone();
        }
    }
    if !running {
        ui.same_line();
        ui.checkbox("No TUN", &mut engine.config.no_tun);
    }
}

fn render_led_strip_content(ui: &Ui, snap: &TelemetrySnapshot) {
    let now = Instant::now();
    let online = snap.link_state == LinkState::Online;
    let off_hook = !matches!(snap.link_state, LinkState::Idle | LinkState::NoCarrier);

    let draw = ui.get_window_draw_list();
    let origin = ui.cursor_screen_pos();
    let avail = ui.content_region_avail();
    let mut x = origin[0] + 6.0;
    let y = origin[1] + (avail[1] * 0.5).clamp(10.0, 18.0);

    x = draw_led_group(
        &draw,
        x,
        y,
        &snap.node_a.name,
        true,
        off_hook,
        snap.node_a.carrier_detect && online,
        snap.node_a.is_tx_lit(now),
        snap.node_a.is_rx_lit(now),
        snap.v42_active && online,
        snap.node_a.is_ec_flashing(now),
        snap.v42bis_active && online,
        snap.node_a.is_dc_lit(now),
        snap.node_a.is_err_lit(now),
    );

    if let Some(ref nb) = snap.node_b {
        x += 18.0;
        draw.add_line(
            [x - 10.0, origin[1] + 2.0],
            [x - 10.0, origin[1] + avail[1].max(22.0) - 2.0],
            EL_GRID,
        )
        .build();
        x = draw_led_group(
            &draw,
            x,
            y,
            &nb.name,
            true,
            off_hook,
            nb.carrier_detect && online,
            nb.is_tx_lit(now),
            nb.is_rx_lit(now),
            snap.v42_active && online,
            nb.is_ec_flashing(now),
            snap.v42bis_active && online,
            nb.is_dc_lit(now),
            nb.is_err_lit(now),
        );
    }

    // Right-aligned compact protocol badge showing active V.42 LAPM / V.42bis telemetry.
    let total_retx = snap.node_a.v42_retransmits
        + snap.node_b.as_ref().map(|b| b.v42_retransmits).unwrap_or(0);
    let badge = if snap.v42_active && snap.v42bis_active {
        format!(
            "V.42 LAPM (Retx:{}) | V.42bis ({:.2}x)",
            total_retx,
            snap.node_a.compression_ratio()
        )
    } else if snap.v42_active {
        format!("V.42 LAPM (Retx:{})", total_retx)
    } else {
        "DIRECT (NO V.42)".to_string()
    };
    let bw = ui.calc_text_size(&badge)[0];
    let right_x = origin[0] + avail[0] - bw - 8.0;
    if right_x > x + 12.0 {
        draw.add_text(
            [right_x.floor(), (y - 6.0).floor()],
            if snap.v42_active { EL_BRIGHT } else { EL_MUTED },
            &badge,
        );
    }

    ui.dummy([avail[0].max(10.0), avail[1].max(22.0)]);
}

#[allow(clippy::too_many_arguments)]
fn draw_led_group(
    draw: &imgui::DrawListMut<'_>,
    mut x: f32,
    y: f32,
    label: &str,
    pwr: bool,
    oh: bool,
    cd: bool,
    txd: bool,
    rxd: bool,
    ec_steady: bool,
    ec_flash: bool,
    dc_steady: bool,
    dc_flash: bool,
    err: bool,
) -> f32 {
    draw.add_text([x, y - 6.0], EL_HOT, label);
    x += (label.len() as f32) * 7.2 + 12.0;

    let leds = [
        ("PWR", pwr, false, EL_BRIGHT),
        ("OH", oh, false, EL_ORANGE),
        ("CD", cd, false, EL_HOT),
        ("SD", txd, false, EL_BRIGHT),
        ("RD", rxd, false, EL_ORANGE),
        ("EC", ec_steady || ec_flash, ec_flash, EL_BRIGHT),
        ("DC", dc_steady || dc_flash, dc_flash, EL_ORANGE),
        ("ERR", err, err, EL_CRIT),
    ];

    for (name, lit, hot_pulse, color) in leds {
        let bx = x.floor();
        let by = (y - 5.0).floor();
        let active_col = if hot_pulse { EL_HOT } else { color };
        if lit {
            // Crisp pixel-snapped square EL indicator block (no anti-aliased circles or soft bloom).
            draw.add_rect([bx, by], [bx + 9.0, by + 9.0], active_col)
                .filled(true)
                .build();
            draw.add_rect([bx + 1.0, by + 1.0], [bx + 4.0, by + 4.0], EL_HOT)
                .filled(true)
                .build();
            draw.add_rect([bx - 1.0, by - 1.0], [bx + 10.0, by + 10.0], EL_HOT)
                .build();
        } else {
            let dim = [color[0] * 0.12, color[1] * 0.12, color[2] * 0.12, 1.0];
            draw.add_rect([bx, by], [bx + 9.0, by + 9.0], dim)
                .filled(true)
                .build();
            draw.add_rect([bx, by], [bx + 9.0, by + 9.0], EL_MUTED)
                .build();
        }
        draw.add_text(
            [bx + 12.0, (y - 6.0).floor()],
            if lit { EL_HOT } else { EL_MUTED },
            name,
        );
        x += if name.len() >= 3 { 48.0 } else { 42.0 };
    }
    x
}

fn render_oscilloscope_content(ui: &Ui, snap: &TelemetrySnapshot, state: &mut DashboardState) {
    let trig_lbl = if state.osc_auto_trigger {
        "Trig: Auto##osct"
    } else {
        "Trig: Off##osct"
    };
    if ui.small_button(trig_lbl) {
        state.osc_auto_trigger = !state.osc_auto_trigger;
    }

    if state.osc_auto_trigger {
        ui.same_line();
        let edge_lbl = match state.osc_trigger_slope {
            TriggerSlope::Rising => "Rise##osce",
            TriggerSlope::Falling => "Fall##osce",
        };
        if ui.small_button(edge_lbl) {
            state.osc_trigger_slope = match state.osc_trigger_slope {
                TriggerSlope::Rising => TriggerSlope::Falling,
                TriggerSlope::Falling => TriggerSlope::Rising,
            };
        }
        ui.same_line();
        ui.set_next_item_width(84.0);
        ui.slider_config("##osc_lvl", -0.75, 0.75)
            .display_format("Lvl:%+.2f")
            .build(&mut state.osc_trigger_level);
    }

    let avail = ui.content_region_avail();
    let h_each = ((avail[1] - 6.0) * 0.5).max(52.0);
    draw_waveform_plot(
        ui,
        &snap.wave_ch0,
        avail[0].max(80.0),
        h_each,
        EL_BRIGHT,
        "CH0: A -> B",
        state.osc_auto_trigger,
        state.osc_trigger_slope,
        state.osc_trigger_level,
    );
    ui.dummy([0.0, 4.0]);
    draw_waveform_plot(
        ui,
        &snap.wave_ch1,
        avail[0].max(80.0),
        h_each,
        EL_ORANGE,
        "CH1: B -> A",
        state.osc_auto_trigger,
        state.osc_trigger_slope,
        state.osc_trigger_level,
    );
}

fn render_fft_content(
    ui: &Ui,
    engine: &ModemEngine,
    snap: &TelemetrySnapshot,
    state: &mut DashboardState,
) {
    let max_hz = if state.fft_voiceband_zoom {
        4_800.0
    } else {
        SAMPLE_RATE as f32 * 0.5
    };
    let zoom_lbl = if state.fft_voiceband_zoom {
        "Band: 0-4.8k##fftz"
    } else {
        "Band: 0-24k##fftz"
    };
    if ui.small_button(zoom_lbl) {
        state.fft_voiceband_zoom = !state.fft_voiceband_zoom;
    }
    ui.same_line();
    let fft_rate_str = if engine.config.preset == ModemPreset::Vx2HyperOfdm {
        if let Some(prof) = snap.negotiated_vx2_profile {
            format!(
                "{:.1}k net / {:.1}k raw ({})",
                prof.net_bitrate_bps() as f32 / 1000.0,
                prof.raw_bitrate_bps() as f32 / 1000.0,
                prof.dominant_qam_name()
            )
        } else {
            format!("{} bps (1024-QAM OFDM)", engine.config.preset.bitrate_bps())
        }
    } else if engine.config.preset == ModemPreset::Vx1HyperBand {
        if let Some(tier) = snap.negotiated_vx1_tier {
            format!("{} bps ({})", tier.bitrate_bps(), tier.code())
        } else {
            format!("{} bps", engine.config.preset.bitrate_bps())
        }
    } else {
        format!("{} bps", engine.config.preset.bitrate_bps())
    };
    ui.text_colored(EL_MUTED, fft_rate_str);

    let avail = ui.content_region_avail();
    let spec_low = engine.visual_spec(false);
    let spec_high = engine.visual_spec(true);
    draw_fft_plot(
        ui,
        &snap.fft_ch0,
        &snap.fft_ch1,
        avail[0].max(80.0),
        avail[1].max(90.0),
        max_hz,
        &spec_low,
        &spec_high,
        engine.config.preset.supports_fdd_mono(),
    );
}

fn render_constellation_content(
    ui: &Ui,
    engine: &ModemEngine,
    snap: &TelemetrySnapshot,
    state: &mut DashboardState,
) {
    if snap.node_b.is_some() {
        let label = match state.constellation_source {
            ConstellationSource::Both => "Both",
            ConstellationSource::NodeBRx => "B RX",
            ConstellationSource::NodeARx => "A RX",
        };
        if ui.small_button(format!("Src: {}##csel", label)) {
            state.constellation_source = match state.constellation_source {
                ConstellationSource::Both => ConstellationSource::NodeBRx,
                ConstellationSource::NodeBRx => ConstellationSource::NodeARx,
                ConstellationSource::NodeARx => ConstellationSource::Both,
            };
        }
        ui.same_line();
    }

    let col_lbl = if state.constellation_color_by_symbol {
        "Sym"
    } else {
        "EVM"
    };
    if ui.small_button(format!("Col: {}##ccol", col_lbl)) {
        state.constellation_color_by_symbol = !state.constellation_color_by_symbol;
    }
    ui.same_line();
    if ui.small_button("Clear##cclr") {
        engine.telemetry.clear_constellations();
    }

    let mut pts: Vec<ConstellationPoint> = Vec::new();
    let evm_pct = match (state.constellation_source, &snap.node_b) {
        (ConstellationSource::NodeBRx, Some(nb)) => {
            pts.extend(nb.constellation.iter().copied());
            nb.evm_rms_percent
        }
        (ConstellationSource::Both, Some(nb)) => {
            pts.extend(snap.node_a.constellation.iter().copied());
            pts.extend(nb.constellation.iter().copied());
            if nb.constellation.is_empty() {
                snap.node_a.evm_rms_percent
            } else if snap.node_a.constellation.is_empty() {
                nb.evm_rms_percent
            } else {
                (snap.node_a.evm_rms_percent + nb.evm_rms_percent) * 0.5
            }
        }
        _ => {
            pts.extend(snap.node_a.constellation.iter().copied());
            snap.node_a.evm_rms_percent
        }
    };

    let spec = engine.visual_spec(false);
    let avail = ui.content_region_avail();
    let plot_h = (avail[1] - 20.0).max(90.0);
    draw_constellation_plot(
        ui,
        &pts,
        &spec,
        avail[0].max(90.0),
        plot_h,
        state.constellation_color_by_symbol,
    );

    let (qual_txt, qual_col) = if pts.is_empty() {
        ("IDLE", EL_MUTED)
    } else if evm_pct < 12.0 {
        ("EXCELLENT", EL_HOT)
    } else if evm_pct < 28.0 {
        ("GOOD", EL_BRIGHT)
    } else if evm_pct < 48.0 {
        ("NOISY", EL_ORANGE)
    } else {
        ("DEGRADED", EL_CRIT)
    };
    ui.text_colored(
        qual_col,
        format!("EVM: {:4.1}% [{}] ({} syms)", evm_pct, qual_txt, pts.len()),
    );
}

/// Find the most recent clean trigger crossing (with Schmitt hysteresis and sub-sample
/// fractional offset) inside `samples` so waveforms lock stably without horizontal drift.
fn find_trigger_start(
    samples: &[f32],
    view_len: usize,
    pre_trigger: usize,
    slope: TriggerSlope,
    level: f32,
) -> Option<f32> {
    if samples.len() <= view_len + 4 {
        return None;
    }
    let post = view_len - pre_trigger;
    let max_trig = samples.len() - post - 1;
    let min_trig = max_trig.saturating_sub(640).max(pre_trigger + 8);
    if min_trig >= max_trig {
        return None;
    }

    // Small Schmitt hysteresis prevents noise ripples near the trigger threshold from jittering.
    let hyst = 0.035f32;

    for i in (min_trig..=max_trig).rev() {
        let s_prev = samples[i - 1];
        let s_cur = samples[i];
        let crossed = match slope {
            TriggerSlope::Rising => s_prev < level && s_cur >= level,
            TriggerSlope::Falling => s_prev > level && s_cur <= level,
        };
        if !crossed {
            continue;
        }
        // Verify signal was genuinely past hysteresis within the preceding 24 samples.
        let lookback_start = i.saturating_sub(24);
        let armed = match slope {
            TriggerSlope::Rising => samples[lookback_start..i]
                .iter()
                .any(|&v| v <= level - hyst),
            TriggerSlope::Falling => samples[lookback_start..i]
                .iter()
                .any(|&v| v >= level + hyst),
        };
        if !armed {
            continue;
        }
        let denom = (s_cur - s_prev).abs().max(1e-6);
        let frac = ((level - s_prev).abs() / denom).clamp(0.0, 1.0);
        let trig_pos = (i - 1) as f32 + frac;
        let start = trig_pos - pre_trigger as f32;
        if start >= 0.0 && (start as usize) + view_len + 1 < samples.len() {
            return Some(start);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn draw_waveform_plot(
    ui: &Ui,
    samples: &[f32],
    width: f32,
    height: f32,
    color: [f32; 4],
    tag: &str,
    auto_trigger: bool,
    trigger_slope: TriggerSlope,
    trigger_level: f32,
) {
    let raw_origin = ui.cursor_screen_pos();
    let origin = [raw_origin[0].floor(), raw_origin[1].floor()];
    let w = width.floor();
    let h = height.floor();
    let end = [origin[0] + w, origin[1] + h];
    let draw = ui.get_window_draw_list();

    draw.add_rect(origin, end, EL_BG_GLASS).filled(true).build();
    draw.add_rect(origin, end, EL_GRID).build();

    let mid_y = (origin[1] + h * 0.5).floor();
    let q1_y = (origin[1] + h * 0.25).floor();
    let q3_y = (origin[1] + h * 0.75).floor();
    draw.add_line([origin[0], mid_y], [end[0], mid_y], EL_AXIS)
        .thickness(1.0)
        .build();
    draw.add_line([origin[0], q1_y], [end[0], q1_y], EL_GRID)
        .thickness(1.0)
        .build();
    draw.add_line([origin[0], q3_y], [end[0], q3_y], EL_GRID)
        .thickness(1.0)
        .build();

    // Crisp 1px vertical graticule divisions.
    for div in 1..8 {
        let gx = (origin[0] + w * (div as f32 / 8.0)).floor();
        draw.add_line([gx, origin[1]], [gx, end[1]], [0.22, 0.14, 0.02, 0.45])
            .thickness(1.0)
            .build();
    }

    let view_len = 512.min(samples.len());
    let pre_trigger = view_len / 8; // Trigger alignment at 12.5% from left edge.
    let scale_y = h * 0.44;

    let trig_start = if auto_trigger {
        find_trigger_start(samples, view_len, pre_trigger, trigger_slope, trigger_level)
    } else {
        None
    };

    // Draw subtle pixel trigger reference lines (vertical pre-trigger mark + horizontal level tick).
    if auto_trigger {
        let tx = (origin[0] + w * (pre_trigger as f32 / (view_len - 1).max(1) as f32)).floor();
        let ty = (mid_y - trigger_level.clamp(-1.0, 1.0) * scale_y).floor();
        let tcol = if trig_start.is_some() {
            [1.0, 0.90, 0.45, 0.45]
        } else {
            [0.45, 0.30, 0.05, 0.35]
        };
        draw.add_line([tx, origin[1]], [tx, end[1]], tcol)
            .thickness(1.0)
            .build();
        draw.add_line([origin[0], ty], [origin[0] + 8.0, ty], EL_HOT)
            .thickness(1.0)
            .build();
    }

    if view_len >= 2 {
        let step_x = w / (view_len - 1) as f32;
        let sample_at = |offset: usize| -> f32 {
            if let Some(start_f) = trig_start {
                let pos = start_f + offset as f32;
                let i0 = pos.floor() as usize;
                let frac = pos - i0 as f32;
                let a = samples[i0];
                let b = samples[(i0 + 1).min(samples.len() - 1)];
                a + (b - a) * frac
            } else {
                samples[samples.len() - view_len + offset]
            }
        };

        let mut prev = [
            origin[0],
            (mid_y - sample_at(0).clamp(-1.0, 1.0) * scale_y).floor(),
        ];
        for i in 1..view_len {
            let cur = [
                (origin[0] + i as f32 * step_x).floor(),
                (mid_y - sample_at(i).clamp(-1.0, 1.0) * scale_y).floor(),
            ];
            draw.add_line(prev, cur, color).thickness(1.0).build();
            prev = cur;
        }
    }

    let tag_w = ui.calc_text_size(tag)[0];
    draw.add_rect(
        [origin[0] + 3.0, origin[1] + 2.0],
        [(origin[0] + 7.0 + tag_w).min(end[0] - 2.0), origin[1] + 15.0],
        EL_BG_GLASS,
    )
    .filled(true)
    .build();
    draw.add_text([origin[0] + 5.0, origin[1] + 2.0], EL_MUTED, tag);
    if auto_trigger {
        let (badge, bcol) = if trig_start.is_some() {
            ("TRIG", EL_HOT)
        } else {
            ("AUTO", EL_MUTED)
        };
        let badge_w = ui.calc_text_size(badge)[0];
        let bx = (end[0] - badge_w - 5.0).floor();
        draw.add_rect(
            [bx - 2.0, origin[1] + 2.0],
            [end[0] - 2.0, origin[1] + 15.0],
            EL_BG_GLASS,
        )
        .filled(true)
        .build();
        draw.add_text([bx, origin[1] + 2.0], bcol, badge);
    }
    ui.dummy([width, height]);
}

#[allow(clippy::too_many_arguments)]
fn draw_fft_plot(
    ui: &Ui,
    fft_ch0: &[f32],
    fft_ch1: &[f32],
    width: f32,
    height: f32,
    max_freq_hz: f32,
    spec_low: &ModemVisualSpec,
    spec_high: &ModemVisualSpec,
    show_high_band_markers: bool,
) {
    let raw_origin = ui.cursor_screen_pos();
    let origin = [raw_origin[0].floor(), raw_origin[1].floor()];
    let w = width.floor();
    let h = height.floor();
    let end = [origin[0] + w, origin[1] + h];
    let draw = ui.get_window_draw_list();

    draw.add_rect(origin, end, EL_BG_GLASS).filled(true).build();
    draw.add_rect(origin, end, EL_GRID).build();

    let nyquist = SAMPLE_RATE as f32 * 0.5;
    let visible_bins = (((max_freq_hz / nyquist) * fft_ch0.len() as f32).round() as usize)
        .clamp(8, fft_ch0.len());

    // Subtle band-boundary ticks: PSTN 300-3400 Hz when zoomed in, or 44.1 kHz passband ceiling (20 / 22.05 kHz) in wideband view.
    if max_freq_hz <= 6000.0 {
        for &edge in &[300.0f32, 3400.0f32] {
            let x = (origin[0] + (edge / max_freq_hz) * w).floor();
            draw.add_line([x, origin[1]], [x, end[1]], [0.42, 0.28, 0.05, 0.45])
                .thickness(1.0)
                .build();
        }
    } else {
        for &(edge, tag) in &[(20_000.0f32, "20k"), (22_050.0f32, "44.1k/2")] {
            if edge <= max_freq_hz {
                let x = (origin[0] + (edge / max_freq_hz) * w).floor();
                draw.add_line([x, origin[1]], [x, end[1]], [0.42, 0.28, 0.05, 0.45])
                    .thickness(1.0)
                    .build();
                if edge == 20_000.0 {
                    let tw = ui.calc_text_size(tag)[0];
                    draw.add_text([(x - tw - 2.0).max(origin[0] + 40.0), end[1] - 14.0], EL_MUTED, tag);
                }
            }
        }
    }

    for db in [-20.0f32, -40.0, -60.0, -80.0] {
        let norm = (db + 90.0) / 90.0;
        let y = (end[1] - norm * h).floor();
        draw.add_line([origin[0], y], [end[0], y], EL_GRID)
            .thickness(1.0)
            .build();
        draw.add_text([origin[0] + 4.0, y - 12.0], EL_MUTED, format!("{:.0}dB", db));
    }

    // Active carrier / tone markers with collision-free label placement across all presets & zoom levels.
    struct FreqMarker {
        freq: f32,
        x: f32,
        line_col: [f32; 4],
        text_col: [f32; 4],
        preferred_row: usize,
        prefer_left: bool,
    }

    let mut markers: Vec<FreqMarker> = Vec::new();
    let mut push_band_markers =
        |freqs: &[f32], line_col: [f32; 4], text_col: [f32; 4], preferred_row: usize| {
            let mut sorted: Vec<f32> = freqs
                .iter()
                .copied()
                .filter(|&f| f <= max_freq_hz)
                .collect();
            sorted.sort_by(|a, b| a.total_cmp(b));
            for (idx, &freq) in sorted.iter().enumerate() {
                let x = (origin[0] + (freq / max_freq_hz).clamp(0.0, 1.0) * w).floor();
                // For a closely spaced tone pair (like V.21 980/1180 or Bell 103 1070/1270),
                // place the lower tone label to the left of its line and the higher tone to the right.
                let close_right = sorted
                    .get(idx + 1)
                    .map(|&nf| {
                        let nx = (origin[0] + (nf / max_freq_hz).clamp(0.0, 1.0) * w).floor();
                        (nx - x) < 38.0
                    })
                    .unwrap_or(false);
                markers.push(FreqMarker {
                    freq,
                    x,
                    line_col,
                    text_col,
                    preferred_row,
                    prefer_left: close_right && idx == 0,
                });
            }
        };

    push_band_markers(
        &spec_low.marker_freqs_hz,
        [1.0, 0.78, 0.15, 0.42],
        EL_HOT,
        0,
    );
    if show_high_band_markers {
        push_band_markers(
            &spec_high.marker_freqs_hz,
            [0.96, 0.47, 0.07, 0.48],
            EL_ORANGE,
            1,
        );
    }

    // First draw all vertical marker guide lines.
    for m in &markers {
        draw.add_line([m.x, origin[1]], [m.x, end[1]], m.line_col)
            .thickness(1.0)
            .build();
    }

    draw_spectrum_bars(&draw, &fft_ch0[..visible_bins], origin, w, h, EL_BRIGHT);
    draw_spectrum_step(&draw, &fft_ch1[..visible_bins], origin, w, h, EL_ORANGE);

    // Draw frequency marker labels on top of spectrum bars with 2D collision avoidance.
    const MAX_LABEL_ROWS: usize = 6;
    let mut occupied: [Vec<(f32, f32)>; MAX_LABEL_ROWS] = Default::default();
    let min_label_x = origin[0] + 40.0; // Stay clear of the left -20dB/-40dB scale text.
    let max_label_x = end[0] - 2.0;

    for m in &markers {
        let text = format!("{:.0}", m.freq);
        let tw = ui.calc_text_size(&text)[0];
        let right_x = (m.x + 3.0).clamp(min_label_x, (max_label_x - tw).max(min_label_x));
        let left_x = (m.x - tw - 3.0).clamp(min_label_x, (max_label_x - tw).max(min_label_x));
        let candidates = if m.prefer_left {
            [left_x, right_x]
        } else {
            [right_x, left_x]
        };

        let mut chosen: Option<(usize, f32)> = None;
        'search: for row_offset in 0..MAX_LABEL_ROWS {
            let row = (m.preferred_row + row_offset) % MAX_LABEL_ROWS;
            for &cx in &candidates {
                let x0 = cx - 2.0;
                let x1 = cx + tw + 2.0;
                let collides = occupied[row].iter().any(|&(ox0, ox1)| x0 < ox1 && x1 > ox0);
                if !collides {
                    chosen = Some((row, cx));
                    break 'search;
                }
            }
        }
        let (row, lx) = chosen.unwrap_or((m.preferred_row, candidates[0]));
        occupied[row].push((lx - 2.0, lx + tw + 2.0));

        let lx = lx.floor();
        let ly = (origin[1] + 3.0 + row as f32 * 13.0).floor();
        if ly + 12.0 < end[1] {
            // Subtle dark backdrop keeps digits sharp over high-amplitude spectrum peaks.
            draw.add_rect([lx - 1.0, ly], [lx + tw + 1.0, ly + 12.0], EL_BG_GLASS)
                .filled(true)
                .build();
            // Short horizontal leader tick if the label had to shift away from its line (e.g. 0-24k zoom).
            if lx > m.x + 5.0 {
                draw.add_line([m.x, ly + 6.0], [lx - 1.0, ly + 6.0], m.line_col)
                    .thickness(1.0)
                    .build();
            } else if lx + tw < m.x - 5.0 {
                draw.add_line([lx + tw + 1.0, ly + 6.0], [m.x, ly + 6.0], m.line_col)
                    .thickness(1.0)
                    .build();
            }
            draw.add_text([lx, ly], m.text_col, &text);
        }
    }

    ui.dummy([width, height]);
}

fn draw_spectrum_bars(
    draw: &imgui::DrawListMut<'_>,
    bins: &[f32],
    origin: [f32; 2],
    width: f32,
    height: f32,
    color: [f32; 4],
) {
    if bins.is_empty() || width < 4.0 {
        return;
    }
    let bottom = origin[1] + height - 1.0;
    // Draw discrete 2px-wide vertical pixel columns with 1px gap for authentic EL dot-matrix look.
    let stride = 3.0f32;
    let cols = (width / stride).floor() as usize;
    if cols == 0 {
        return;
    }
    let bar_fill = [color[0], color[1], color[2], 0.55];
    for c in 0..cols {
        let bin_start = (c * bins.len()) / cols;
        let bin_end = (((c + 1) * bins.len()) / cols).max(bin_start + 1).min(bins.len());
        let peak_db = bins[bin_start..bin_end]
            .iter()
            .copied()
            .fold(-90.0f32, f32::max);
        let norm = ((peak_db.clamp(-90.0, 0.0) + 90.0) / 90.0).clamp(0.0, 1.0);
        let top_y = (bottom - norm * (height - 6.0)).floor();
        let x0 = origin[0] + (c as f32) * stride + 1.0;
        if top_y < bottom - 1.0 {
            draw.add_rect([x0, top_y], [x0 + 2.0, bottom], bar_fill)
                .filled(true)
                .build();
            // Bright 2x2 pixel peak cap at top of each column.
            draw.add_rect([x0, top_y], [x0 + 2.0, (top_y + 2.0).min(bottom)], EL_HOT)
                .filled(true)
                .build();
        }
    }
}

fn draw_spectrum_step(
    draw: &imgui::DrawListMut<'_>,
    bins: &[f32],
    origin: [f32; 2],
    width: f32,
    height: f32,
    color: [f32; 4],
) {
    if bins.len() < 2 {
        return;
    }
    let step_x = width / (bins.len() - 1) as f32;
    let bottom = origin[1] + height - 1.0;
    let map_y = |db: f32| (bottom - ((db.clamp(-90.0, 0.0) + 90.0) / 90.0) * (height - 6.0)).floor();

    let mut prev = [origin[0], map_y(bins[0])];
    for (i, &db) in bins.iter().enumerate().skip(1) {
        let x = (origin[0] + i as f32 * step_x).floor();
        let y = map_y(db);
        // Staircase orthogonal step segments (no diagonal anti-aliased slopes).
        draw.add_line(prev, [x, prev[1]], color)
            .thickness(1.0)
            .build();
        draw.add_line([x, prev[1]], [x, y], color)
            .thickness(1.0)
            .build();
        prev = [x, y];
    }
}

/// Draw the 2D Constellation Diagram (real baseband I/Q for QAM/DPSK, or bipolar for FSK).
fn draw_constellation_plot(
    ui: &Ui,
    points: &[ConstellationPoint],
    spec: &ModemVisualSpec,
    width: f32,
    height: f32,
    color_by_symbol: bool,
) {
    let raw_origin = ui.cursor_screen_pos();
    let origin = [raw_origin[0].floor(), raw_origin[1].floor()];
    let w = width.floor();
    let h = height.floor();
    let end = [origin[0] + w, origin[1] + h];
    let draw = ui.get_window_draw_list();

    draw.add_rect(origin, end, EL_BG_GLASS).filled(true).build();
    draw.add_rect(origin, end, EL_GRID).build();

    let cx = (origin[0] + w * 0.5).floor();
    let cy = (origin[1] + h * 0.5).floor();
    let radius = (w.min(h) * 0.44).floor().max(20.0);
    let half_r = (radius * 0.5).floor();

    // Pixel-crisp circular reference rings (aliased 1px lines matching ImGui bitmap style).
    draw_pixel_circle(&draw, cx, cy, radius, EL_GRID);
    draw_pixel_circle(&draw, cx, cy, half_r, [0.26, 0.17, 0.03, 0.55]);

    // Crisp 1px decision boundary axes.
    draw.add_line([origin[0] + 4.0, cy], [end[0] - 4.0, cy], EL_AXIS)
        .thickness(1.0)
        .build();
    draw.add_line([cx, origin[1] + 4.0], [cx, end[1] - 4.0], EL_AXIS)
        .thickness(1.0)
        .build();

    let x_lbl_w = ui.calc_text_size(spec.axis_x_label)[0];
    draw.add_text(
        [(end[0] - x_lbl_w - 5.0).floor(), (end[1] - 15.0).floor()],
        EL_MUTED,
        spec.axis_x_label,
    );
    draw.add_text([cx + 4.0, origin[1] + 3.0], EL_MUTED, spec.axis_y_label);

    // Ideal constellation target reticles:
    // - 256/1024-QAM (`mega_dense`): 1x1px dim micro-grid dots (zero clutter across 32x32 lattice!)
    // - 32/64-QAM (`ultra_dense`): tiny 3px crosshairs
    // - 16-QAM (`dense`): 4px crosshairs; 2/4-point: full reticles.
    let mega_dense = spec.constellation_targets.len() >= 256;
    let ultra_dense = spec.constellation_targets.len() >= 32;
    let dense = spec.constellation_targets.len() >= 16;
    let arm = if ultra_dense {
        3.0
    } else if dense {
        4.0
    } else {
        7.0
    };
    let box_r = if ultra_dense {
        1.0
    } else if dense {
        2.0
    } else {
        4.0
    };
    for &(tx, ty, bits_label) in &spec.constellation_targets {
        let px = (cx + tx * radius).floor();
        let py = (cy - ty * radius).floor();
        if mega_dense {
            let dot_col = [1.0, 0.85, 0.35, 0.36];
            draw.add_rect([px, py], [px + 1.0, py + 1.0], dot_col)
                .filled(true)
                .build();
        } else {
            let target_col = [
                1.0,
                0.90,
                0.45,
                if ultra_dense {
                    0.62
                } else if dense {
                    0.72
                } else {
                    0.90
                },
            ];
            draw.add_line([px - arm, py], [px + arm, py], target_col)
                .thickness(1.0)
                .build();
            draw.add_line([px, py - arm], [px, py + arm], target_col)
                .thickness(1.0)
                .build();
            draw.add_rect(
                [px - box_r, py - box_r],
                [px + box_r + 1.0, py + box_r + 1.0],
                target_col,
            )
            .build();
            if !bits_label.is_empty() {
                draw.add_text([px + 5.0, py - 12.0], EL_HOT, bits_label);
            }
        }
    }

    // Demodulated symbol dots rendered as crisp 1x1 / 2x2 / 3x3 integer-snapped pixel squares.
    let total = points.len().max(1) as f32;
    let sym_palette: [[f32; 4]; 4] = [
        EL_HOT,
        EL_BRIGHT,
        EL_ORANGE,
        [1.00, 0.62, 0.28, 1.0],
    ];
    for (idx, pt) in points.iter().enumerate() {
        let age = (idx as f32 + 1.0) / total;
        let alpha = if mega_dense {
            0.35 + 0.65 * age
        } else {
            0.22 + 0.78 * age * age
        };
        let base_col = if color_by_symbol {
            sym_palette[(pt.symbol as usize) % sym_palette.len()]
        } else if pt.evm < 0.18 {
            EL_HOT
        } else if pt.evm < 0.42 {
            EL_ORANGE
        } else {
            EL_CRIT
        };
        let col = [base_col[0], base_col[1], base_col[2], alpha];
        let px = (cx + pt.x * radius)
            .floor()
            .clamp(origin[0] + 2.0, end[0] - 4.0);
        let py = (cy - pt.y * radius)
            .floor()
            .clamp(origin[1] + 2.0, end[1] - 4.0);
        if mega_dense {
            let sz = if idx + 24 >= points.len() { 2.0 } else { 1.0 };
            draw.add_rect([px, py], [px + sz, py + sz], col)
                .filled(true)
                .build();
        } else {
            let sz = if idx + 12 >= points.len() { 3.0 } else { 2.0 };
            draw.add_rect([px - 1.0, py - 1.0], [px - 1.0 + sz, py - 1.0 + sz], col)
                .filled(true)
                .build();
        }
    }

    if points.is_empty() {
        draw.add_text(
            [(cx - 64.0).floor(), (cy + radius * 0.55).floor()],
            EL_MUTED,
            "Waiting for carrier...",
        );
    }

    ui.dummy([width, height]);
}

fn render_node_content(ui: &Ui, node: &NodeTelemetry, accent: [f32; 4]) {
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

/// Draw a pixel-snapped aliased circle using integer-quantized segments (no AA blur).
fn draw_pixel_circle(draw: &imgui::DrawListMut<'_>, cx: f32, cy: f32, radius: f32, color: [f32; 4]) {
    let steps = ((radius * 1.6) as usize).clamp(24, 96);
    let mut prev = [(cx + radius).floor(), cy.floor()];
    for i in 1..=steps {
        let ang = std::f32::consts::TAU * (i as f32 / steps as f32);
        let cur = [(cx + ang.cos() * radius).floor(), (cy + ang.sin() * radius).floor()];
        draw.add_line(prev, cur, color).thickness(1.0).build();
        prev = cur;
    }
}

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

/// Draw a compact pixel-sharp amber EL horizontal RX level VU meter (`-48..0 dBFS`).
fn draw_rx_vu_meter(ui: &Ui, width: f32, db: f32) {
    let raw = ui.cursor_screen_pos();
    let x0 = raw[0].floor();
    let y0 = raw[1].floor();
    let w = width.floor().max(80.0);
    let h = 14.0;
    let draw = ui.get_window_draw_list();

    draw.add_rect([x0, y0], [x0 + w, y0 + h], EL_BG_GLASS)
        .filled(true)
        .build();
    draw.add_rect([x0, y0], [x0 + w, y0 + h], EL_GRID).build();

    let norm = ((db + 48.0) / 48.0).clamp(0.0, 1.0);
    let inner_w = (w - 4.0).max(1.0);
    let segs = 24usize;
    let lit_segs = (norm * segs as f32).round() as usize;
    let seg_step = inner_w / segs as f32;
    for s in 0..lit_segs {
        let sx0 = (x0 + 2.0 + s as f32 * seg_step).floor();
        let sx1 = (x0 + 2.0 + (s + 1) as f32 * seg_step - 1.0).floor().max(sx0 + 1.0);
        let col = if s >= 21 {
            EL_CRIT
        } else if s >= 16 {
            EL_ORANGE
        } else {
            EL_BRIGHT
        };
        draw.add_rect([sx0, y0 + 2.0], [sx1, y0 + h - 2.0], col)
            .filled(true)
            .build();
    }

    let lbl = if db <= -47.5 {
        "RX: --- dBFS".to_string()
    } else {
        format!("RX: {:5.1} dBFS", db)
    };
    let tw = ui.calc_text_size(&lbl)[0];
    let tx = (x0 + (w - tw) * 0.5).floor();
    draw.add_rect([tx - 2.0, y0 + 1.0], [tx + tw + 2.0, y0 + h - 1.0], EL_BG_GLASS)
        .filled(true)
        .build();
    draw.add_text(
        [tx, y0 + 1.0],
        if db > -3.0 { EL_CRIT } else { EL_HOT },
        &lbl,
    );
    ui.dummy([width, h]);
}

fn render_help_content(ui: &Ui, engine: &ModemEngine, state: &mut DashboardState) {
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

fn render_about_content(ui: &Ui, close_clicked: &mut bool) {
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

fn render_packets_content(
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

        for pkt in &snap.packets {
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

fn render_logs_content(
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
        for line in &snap.logs {
            ui.text_wrapped(line);
        }
        if state.auto_scroll_logs && ui.scroll_y() >= ui.scroll_max_y() - 20.0 {
            ui.set_scroll_here_y();
        }
    });
}

fn render_at_terminal_content(ui: &Ui, engine: &mut ModemEngine, state: &mut DashboardState) {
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

/// Real-time EL Amber Channel Diagnostics window:
/// - 228-subcarrier SNR curve (`0.38..21.66 kHz`) with QAM margin guides
/// - 8-subband adaptive QAM Bit-Loading bars (`OFF / QPSK / 16 / 64 / 256 / 1024-QAM`)
/// - Live V.X2 Dynamic SRA switch counter + AEC ERLE status
fn render_channel_diag_content(
    ui: &Ui,
    engine: &mut ModemEngine,
    snap: &TelemetrySnapshot,
    state: &mut DashboardState,
) {
    if snap.node_b.is_some() {
        let src_lbl = if state.diag_show_node_b {
            "View: B RX##cd_src"
        } else {
            "View: A RX##cd_src"
        };
        if ui.small_button(src_lbl) {
            state.diag_show_node_b = !state.diag_show_node_b;
        }
        ui.same_line();
    }

    let mut sra_on = engine.config.sra_enabled;
    if ui.checkbox("SRA##cd_sra", &mut sra_on) {
        engine.config.sra_enabled = sra_on;
        engine.telemetry.push_log(format!(
            "V.X2 Dynamic SRA: {} (active on connect)",
            if sra_on { "ON" } else { "OFF" }
        ));
    }

    let node = if state.diag_show_node_b {
        snap.node_b.as_ref().unwrap_or(&snap.node_a)
    } else {
        &snap.node_a
    };

    ui.same_line();
    ui.text_colored(EL_BRIGHT, format!("SRA:{}", node.sra_switches));
    if node.aec_erle_db > 0.1 || node.aec_delay_ms > 0.1 {
        ui.same_line();
        ui.text_colored(
            EL_ORANGE,
            format!("ERLE:{:.1}dB ({:.1}ms)", node.aec_erle_db, node.aec_delay_ms),
        );
    }

    let rx_lbl = node
        .rx_vx2_profile
        .or(snap.negotiated_vx2_profile)
        .map(|p| p.label())
        .unwrap_or_else(|| "Awaiting V.X2".to_string());
    ui.text_colored(EL_HOT, rx_lbl);

    let avail = ui.content_region_avail();
    let w = avail[0].max(100.0).floor();
    let total_h = avail[1].max(110.0).floor();
    let has_aec_ir = !node.aec_ir_preview.is_empty();
    let (upper_h, lower_h, aec_h) = if has_aec_ir {
        let ah = (total_h * 0.24).floor().clamp(38.0, 64.0);
        let rem = (total_h - ah - 10.0).max(80.0);
        let uh = (rem * 0.54).floor().max(42.0);
        let lh = (rem - uh - 4.0).floor().max(38.0);
        (uh, lh, ah)
    } else {
        let uh = (total_h * 0.56).floor().max(54.0);
        let lh = (total_h - uh - 6.0).floor().max(50.0);
        (uh, lh, 0.0)
    };

    // 1. Upper plot: 228-bin live subcarrier SNR (0..55 dB) with QAM threshold guide lines.
    {
        let raw = ui.cursor_screen_pos();
        let origin = [raw[0].floor(), raw[1].floor()];
        let end = [origin[0] + w, origin[1] + upper_h];
        let draw = ui.get_window_draw_list();

        draw.add_rect(origin, end, EL_BG_GLASS).filled(true).build();
        draw.add_rect(origin, end, EL_GRID).build();

        // Horizontal QAM threshold guide lines.
        let guides = [
            (35.5f32, "1024Q", EL_HOT),
            (29.0f32, "256Q", EL_BRIGHT),
            (22.0f32, "64Q", EL_ORANGE),
            (15.0f32, "16Q", EL_MID),
        ];
        for (db, tag, col) in guides {
            let y = (end[1] - (db / 55.0) * upper_h).floor();
            draw.add_line([origin[0], y], [end[0], y], [col[0], col[1], col[2], 0.25])
                .thickness(1.0)
                .build();
            draw.add_text([origin[0] + 3.0, (y - 11.0).max(origin[1] + 1.0)], EL_MUTED, tag);
        }

        if !node.bin_snr_db.is_empty() {
            let n = node.bin_snr_db.len();
            let plot_x0 = origin[0] + 38.0;
            let plot_w = (w - 40.0).max(20.0);
            let step_x = plot_w / (n.saturating_sub(1).max(1)) as f32;
            let mut prev = [
                plot_x0.floor(),
                (end[1] - (node.bin_snr_db[0].clamp(0.0, 55.0) / 55.0) * upper_h).floor(),
            ];
            for (i, &snr) in node.bin_snr_db.iter().enumerate().skip(1) {
                let x = (plot_x0 + i as f32 * step_x).floor();
                let y = (end[1] - (snr.clamp(0.0, 55.0) / 55.0) * upper_h).floor();
                let col = if snr >= 35.5 {
                    EL_HOT
                } else if snr >= 22.0 {
                    EL_BRIGHT
                } else if snr >= 15.0 {
                    EL_ORANGE
                } else {
                    EL_CRIT
                };
                draw.add_line(prev, [x, y], col).thickness(1.0).build();
                prev = [x, y];
            }
        } else {
            draw.add_text(
                [origin[0] + 44.0, (origin[1] + upper_h * 0.45).floor()],
                EL_MUTED,
                "Subcarrier SNR curve activates in V.X2 OFDM mode",
            );
        }
        draw.add_text(
            [end[0] - 88.0, origin[1] + 2.0],
            EL_MUTED,
            "0.4-21.7 kHz",
        );
        ui.dummy([w, upper_h]);
    }

    ui.dummy([0.0, 4.0]);

    // 2. Lower plot: 8-Subband Adaptive QAM Bit-Loading Bars (`SB0..SB7`).
    {
        let raw = ui.cursor_screen_pos();
        let origin = [raw[0].floor(), raw[1].floor()];
        let end = [origin[0] + w, origin[1] + lower_h];
        let draw = ui.get_window_draw_list();

        draw.add_rect(origin, end, EL_BG_GLASS).filled(true).build();
        draw.add_rect(origin, end, EL_GRID).build();

        let prof = node.rx_vx2_profile.or(snap.negotiated_vx2_profile);
        let pad_x = 6.0;
        let col_w = ((w - pad_x * 2.0) / 8.0).max(16.0);
        let bar_top = origin[1] + 15.0;
        let bar_bot = end[1] - 15.0;
        let bar_max_h = (bar_bot - bar_top).max(12.0);

        for sb in 0..8 {
            let bx0 = (origin[0] + pad_x + sb as f32 * col_w + 2.0).floor();
            let bx1 = (origin[0] + pad_x + (sb + 1) as f32 * col_w - 3.0)
                .floor()
                .max(bx0 + 6.0);
            let bits = prof.map(|p| p.subband_bits[sb]).unwrap_or(0);
            let snr = node.subband_snr_db[sb];

            let frac = (bits as f32 / 10.0).clamp(0.0, 1.0);
            let fill_h = (bar_max_h * frac).floor();
            let col = match bits {
                10 => EL_HOT,
                8 => EL_BRIGHT,
                6 => EL_ORANGE,
                4 => EL_MID,
                2 => [0.65, 0.35, 0.05, 1.0],
                _ => [0.18, 0.11, 0.02, 0.6],
            };
            if bits > 0 {
                draw.add_rect([bx0, bar_bot - fill_h], [bx1, bar_bot], col)
                    .filled(true)
                    .build();
            }
            draw.add_rect([bx0, bar_top], [bx1, bar_bot], EL_GRID).build();

            let qam_lbl = match bits {
                10 => "1024",
                8 => "256",
                6 => "64",
                4 => "16",
                2 => "QPSK",
                _ => "OFF",
            };
            draw.add_text([bx0 + 1.0, origin[1] + 2.0], if bits > 0 { EL_HOT } else { EL_MUTED }, qam_lbl);
            let bot_lbl = if snr > 0.5 {
                format!("S{}:{:.0}", sb, snr)
            } else {
                format!("SB{}", sb)
            };
            draw.add_text([bx0 + 1.0, bar_bot + 1.0], EL_MUTED, &bot_lbl);
        }

        ui.dummy([w, lower_h]);
    }

    // 3. Optional AEC Echo Impulse Response strip (`0..53.3 ms` after `D_bulk`) when AEC is active.
    if has_aec_ir && aec_h > 10.0 {
        ui.dummy([0.0, 4.0]);
        let raw = ui.cursor_screen_pos();
        let origin = [raw[0].floor(), raw[1].floor()];
        let end = [origin[0] + w, origin[1] + aec_h];
        let draw = ui.get_window_draw_list();

        draw.add_rect(origin, end, EL_BG_GLASS).filled(true).build();
        draw.add_rect(origin, end, EL_GRID).build();

        let n = node.aec_ir_preview.len().max(1);
        let plot_top = origin[1] + 13.0;
        let plot_bot = end[1] - 2.0;
        let plot_h = (plot_bot - plot_top).max(10.0);
        let bar_w = ((w - 8.0) / n as f32).max(2.0);
        for (i, &amp) in node.aec_ir_preview.iter().enumerate() {
            let bx0 = (origin[0] + 4.0 + i as f32 * bar_w).floor();
            let bx1 = (bx0 + (bar_w - 1.0).max(1.0)).floor();
            let bh = (amp.clamp(0.0, 1.0) * plot_h).floor();
            if bh >= 1.0 {
                let col = if amp > 0.55 {
                    EL_HOT
                } else if amp > 0.20 {
                    EL_ORANGE
                } else {
                    EL_MID
                };
                draw.add_rect([bx0, plot_bot - bh], [bx1, plot_bot], col)
                    .filled(true)
                    .build();
            }
        }
        draw.add_text(
            [origin[0] + 4.0, origin[1] + 1.0],
            EL_HOT,
            format!(
                "AEC Echo IR (0..53ms) | ERLE:{:.1}dB D:{:.1}ms",
                node.aec_erle_db, node.aec_delay_ms
            ),
        );
        ui.dummy([w, aec_h]);
    }
}
