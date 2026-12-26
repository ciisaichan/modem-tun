//! Modular Dear ImGui Docking cockpit styled after a retro 585nm Amber Electroluminescent
//! (EL) flat-panel instrument display.
//!
//! Every functional area is an independent dockable window that can be freely moved, resized,
//! split-tiled, or merged into tab groups inside the main viewport dockspace.

mod channel_diag;
mod control;
mod help_about;
mod inspector;
mod layout;
mod plots;
mod theme;

use std::ptr::null;
use std::time::Instant;

use imgui::{sys, Ui};

use crate::at::AtProcessor;
use crate::dsp::handshake::DIAL_NUMBER;
use crate::engine::ModemEngine;

pub use self::layout::LayoutPreset;
pub use self::theme::apply_el_amber_theme;

use self::channel_diag::render_channel_diag_content;
use self::control::{render_controls_content, render_led_strip_content};
use self::help_about::{render_about_content, render_help_content};
use self::inspector::{
    render_at_terminal_content, render_logs_content, render_node_content, render_packets_content,
};
use self::layout::{
    build_dock_layout, render_main_menu_bar, WIN_ABOUT, WIN_AT_TERMINAL, WIN_CHANNEL_DIAG,
    WIN_CONSTELLATION, WIN_CONTROL, WIN_FFT, WIN_HELP, WIN_LEDS, WIN_LOGS, WIN_NODE_A, WIN_NODE_B,
    WIN_OSC, WIN_PACKETS,
};
use self::plots::{
    render_constellation_content, render_fft_content, render_oscilloscope_content,
};
use self::theme::{EL_BRIGHT, EL_ORANGE};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ConstellationSource {
    NodeBRx,
    NodeARx,
    Both,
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
    /// Per-window `(title, scroll_max_x, scroll_max_y)` captured in tests to audit scrollbars.
    #[cfg(test)]
    pub test_window_scroll_max: Vec<(&'static str, f32, f32)>,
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
            show_at_terminal: false,
            show_channel_diag: false,
            diag_show_node_b: false,
            show_help: false,
            show_about: false,
            copied_hint: None,
            at: AtProcessor::new(DIAL_NUMBER, false, 0.18),
            at_input: String::with_capacity(128),
            at_history_cursor: None,
            at_scroll_to_bottom: true,
            at_refocus_input: false,
            #[cfg(test)]
            test_window_scroll_max: Vec::new(),
        }
    }
}

#[inline]
fn record_test_scroll(_ui: &Ui, _state: &mut DashboardState, _title: &'static str) {
    #[cfg(test)]
    {
        _state
            .test_window_scroll_max
            .push((_title, _ui.scroll_max_x(), _ui.scroll_max_y()));
    }
}

/// Render the dockspace host, main menu bar, and all modular dockable windows.
pub fn render_dashboard(ui: &Ui, engine: &mut ModemEngine, state: &mut DashboardState) {
    #[cfg(test)]
    state.test_window_scroll_max.clear();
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
        state.show_at_terminal = false;
        state.show_channel_diag = false;
        build_dock_layout(dockspace_id, preset, snap.node_b.is_some());
    }

    // 3. Render every modular component as its own dockable Dear ImGui window.
    if state.show_leds {
        let mut open = state.show_leds;
        ui.window(WIN_LEDS).opened(&mut open).build(|| {
            render_led_strip_content(ui, &snap);
            record_test_scroll(ui, state, WIN_LEDS);
        });
        state.show_leds = open;
    }

    if state.show_control {
        let mut open = state.show_control;
        ui.window(WIN_CONTROL).opened(&mut open).build(|| {
            render_controls_content(ui, engine, &snap, state);
            record_test_scroll(ui, state, WIN_CONTROL);
        });
        state.show_control = open;
    }

    if state.show_osc {
        let mut open = state.show_osc;
        ui.window(WIN_OSC).opened(&mut open).build(|| {
            render_oscilloscope_content(ui, &snap, state);
            record_test_scroll(ui, state, WIN_OSC);
        });
        state.show_osc = open;
    }

    if state.show_fft {
        let mut open = state.show_fft;
        ui.window(WIN_FFT).opened(&mut open).build(|| {
            render_fft_content(ui, engine, &snap, state);
            record_test_scroll(ui, state, WIN_FFT);
        });
        state.show_fft = open;
    }

    if state.show_constellation {
        let mut open = state.show_constellation;
        ui.window(WIN_CONSTELLATION).opened(&mut open).build(|| {
            render_constellation_content(ui, engine, &snap, state);
            record_test_scroll(ui, state, WIN_CONSTELLATION);
        });
        state.show_constellation = open;
    }

    if state.show_node_a {
        let mut open = state.show_node_a;
        ui.window(WIN_NODE_A).opened(&mut open).build(|| {
            render_node_content(ui, &snap.node_a, EL_BRIGHT);
            record_test_scroll(ui, state, WIN_NODE_A);
        });
        state.show_node_a = open;
    }

    if let Some(ref nb) = snap.node_b {
        if state.show_node_b {
            let mut open = state.show_node_b;
            ui.window(WIN_NODE_B).opened(&mut open).build(|| {
                render_node_content(ui, nb, EL_ORANGE);
                record_test_scroll(ui, state, WIN_NODE_B);
            });
            state.show_node_b = open;
        }
    }

    if state.show_packets {
        let mut open = state.show_packets;
        ui.window(WIN_PACKETS).opened(&mut open).build(|| {
            render_packets_content(ui, engine, &snap, state);
            record_test_scroll(ui, state, WIN_PACKETS);
        });
        state.show_packets = open;
    }

    if state.show_logs {
        let mut open = state.show_logs;
        ui.window(WIN_LOGS).opened(&mut open).build(|| {
            render_logs_content(ui, engine, &snap, state);
            record_test_scroll(ui, state, WIN_LOGS);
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
                record_test_scroll(ui, state, WIN_AT_TERMINAL);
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
                record_test_scroll(ui, state, WIN_CHANNEL_DIAG);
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
                record_test_scroll(ui, state, WIN_HELP);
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
                record_test_scroll(ui, state, WIN_ABOUT);
            });
        state.show_about = open && !close_clicked;
    }
}
