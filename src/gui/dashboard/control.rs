//! Modem control sidebar (Pinned action/status header + 2-tab `Modem` / `Net & Link` cockpit)
//! and hardware 8-LED status rack.

use std::time::Instant;

use imgui::{Drag, ItemHoveredFlags, TabItem, TabItemFlags, Ui};

use crate::config::{DuplexMode, HandshakeStyle, ModemPreset, NodeRole, RegionCode};
use crate::engine::ModemEngine;
use crate::telemetry::{LinkState, TelemetrySnapshot};

use super::theme::{EL_BG_GLASS, EL_BRIGHT, EL_CRIT, EL_GRID, EL_HOT, EL_MUTED, EL_ORANGE};
use super::{ControlTab, DashboardState};

const EL_OK_GREEN: [f32; 4] = [0.35, 0.90, 0.42, 1.0];

pub(super) fn render_controls_content(
    ui: &Ui,
    engine: &mut ModemEngine,
    _snap: &TelemetrySnapshot,
    state: &mut DashboardState,
) {
    let running = engine.is_running();
    let avail_w = ui.content_region_avail()[0];
    let net_check = engine.config.validate_network();
    let dial_blocked_err = if !engine.config.no_tun {
        net_check.as_ref().err().cloned()
    } else {
        None
    };

    if let Some(ref err) = state.last_error_banner {
        let short_err = fit_text_to_width(ui, &format!("ERR: {}", err), avail_w);
        ui.text_colored(EL_CRIT, short_err);
        if ui.is_item_hovered() {
            ui.tooltip_text(err);
        }
    }

    // ------------------------------------------------------------------------
    // Pinned Top Header: Dial/Hang Up, active session quick actions, mode badge,
    // and optional auto-Virtual-Wire notice banner.
    // ------------------------------------------------------------------------
    if !running {
        let _dis = ui.begin_disabled(dial_blocked_err.is_some());
        let _btn = ui.push_style_color(imgui::StyleColor::Button, [0.34, 0.23, 0.03, 1.0]);
        let _hov = ui.push_style_color(imgui::StyleColor::ButtonHovered, [0.50, 0.34, 0.05, 1.0]);
        let _txt = ui.push_style_color(imgui::StyleColor::Text, EL_HOT);
        if ui.button_with_size("DIAL / CONNECT", [avail_w, 22.0]) {
            match engine.connect() {
                Ok(()) => state.last_error_banner = None,
                Err(e) => {
                    engine.telemetry.push_log(format!("Connect failed: {}", e));
                    state.last_error_banner = Some(e);
                }
            }
        }
        drop((_txt, _hov, _btn, _dis));
        if let Some(ref net_err) = dial_blocked_err {
            if ui.is_item_hovered_with_flags(ItemHoveredFlags::ALLOW_WHEN_DISABLED) {
                ui.tooltip_text(format!(
                    "Invalid TUN network configuration (fix in Net & Link tab or enable No TUN):\n{}",
                    net_err
                ));
            }
        }
    } else {
        let _btn = ui.push_style_color(imgui::StyleColor::Button, [0.46, 0.11, 0.03, 1.0]);
        let _hov = ui.push_style_color(imgui::StyleColor::ButtonHovered, [0.64, 0.16, 0.04, 1.0]);
        let _txt = ui.push_style_color(imgui::StyleColor::Text, EL_HOT);
        if ui.button_with_size("HANG UP", [avail_w, 22.0]) {
            engine.hang_up();
            state.last_error_banner = None;
        }
        drop((_txt, _hov, _btn));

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
    }

    // 1-line compact mode summary badge (auto-compacts at narrow widths; full details on hover).
    render_mode_summary_badge(ui, engine, avail_w);

    // Compact 1-line amber notice when Virtual Wire was auto-enabled due to missing virtual cable.
    if engine.config.virtual_wire {
        if let Some(notice_full) = engine.auto_virtual_wire_notice.clone() {
            let mut dismiss = false;
            let row_h = ui.frame_height();
            let raw = ui.cursor_screen_pos();
            let start_x = ui.cursor_pos()[0];
            let x0 = raw[0].floor();
            let y0 = raw[1].floor();
            let w = avail_w.floor();
            let draw = ui.get_window_draw_list();
            draw.add_rect([x0, y0], [x0 + w, y0 + row_h], [0.22, 0.12, 0.01, 1.0])
                .filled(true)
                .build();
            draw.add_rect([x0, y0], [x0 + w, y0 + row_h], EL_ORANGE)
                .build();

            let close_w = 20.0;
            let banner_text = fit_text_to_width(
                ui,
                "No virtual cable -> Virtual Wire",
                (w - close_w - 10.0).max(40.0),
            );
            ui.set_cursor_pos([start_x + 4.0, ui.cursor_pos()[1]]);
            ui.align_text_to_frame_padding();
            ui.text_colored(EL_HOT, &banner_text);
            if ui.is_item_hovered() {
                ui.tooltip_text(&notice_full);
            }

            ui.same_line_with_pos(start_x + (w - close_w - 1.0).max(40.0));
            let _btn = ui.push_style_color(imgui::StyleColor::Button, [0.34, 0.17, 0.02, 1.0]);
            let _hov =
                ui.push_style_color(imgui::StyleColor::ButtonHovered, [0.55, 0.28, 0.04, 1.0]);
            let _txt = ui.push_style_color(imgui::StyleColor::Text, EL_HOT);
            let _pad = ui.push_style_var(imgui::StyleVar::FramePadding([0.0, 2.0]));
            if ui.button_with_size("x##dismiss_auto_vw", [close_w, row_h]) {
                dismiss = true;
            }
            if ui.is_item_hovered() {
                ui.tooltip_text("Dismiss notice");
            }
            drop((_pad, _txt, _hov, _btn));
            if dismiss {
                engine.auto_virtual_wire_notice = None;
            }
        }
    }

    // ------------------------------------------------------------------------
    // 2-Tab Bar: `Modem` (audio/PHY controls) | `Net & Link` (topology/TUN/V.42/Hayes)
    // ------------------------------------------------------------------------
    let req_tab = state.requested_control_tab.take();
    if let Some(_tb) = ui.tab_bar("##ctrl_tabs") {
        let modem_flags = if req_tab == Some(ControlTab::Modem) {
            TabItemFlags::SET_SELECTED
        } else {
            TabItemFlags::empty()
        };
        if let Some(_t) = TabItem::new("Modem##ctrl_tab_modem")
            .flags(modem_flags)
            .begin(ui)
        {
            render_modem_tab(ui, engine, state, running);
        }

        let net_flags = if req_tab == Some(ControlTab::NetAndLink) {
            TabItemFlags::SET_SELECTED
        } else {
            TabItemFlags::empty()
        };
        if let Some(_t) = TabItem::new("Net & Link##ctrl_tab_net")
            .flags(net_flags)
            .begin(ui)
        {
            render_net_link_tab(ui, engine, state, running, &net_check);
        }
    }
}

fn render_mode_summary_badge(ui: &Ui, engine: &ModemEngine, avail_w: f32) {
    let mode_full = if engine.config.is_loopback {
        "Loopback".to_string()
    } else {
        format!("Node:{}", engine.config.node_role.label())
    };
    let mode_short = if engine.config.is_loopback {
        "LB"
    } else {
        match engine.config.node_role {
            NodeRole::Caller => "Node:Clr",
            NodeRole::Answerer => "Node:Ans",
        }
    };
    let ip_pair = compact_ip_pair(&engine.config.local_ip, &engine.config.peer_ip);
    let mut tags_full = String::new();
    let mut tags_short = String::new();
    if engine.config.no_tun {
        tags_full.push_str(" [Dry-Run]");
        tags_short.push_str(" [Dry]");
    }
    if engine.config.virtual_wire {
        tags_full.push_str(" [VWire]");
        tags_short.push_str(" [VW]");
    }

    let full = format!(
        "{} | {} | MTU {}{}",
        mode_full, ip_pair, engine.config.mtu, tags_full
    );
    let display = if ui.calc_text_size(&full)[0] <= avail_w {
        full.clone()
    } else {
        let mid = format!(
            "{} | {} | {}{}",
            mode_full, ip_pair, engine.config.mtu, tags_short
        );
        if ui.calc_text_size(&mid)[0] <= avail_w {
            mid
        } else {
            let compact = format!(
                "{} | {} | {}{}",
                mode_short, ip_pair, engine.config.mtu, tags_short
            );
            fit_text_to_width(ui, &compact, avail_w)
        }
    };

    ui.text_colored(EL_MUTED, display);
    if ui.is_item_hovered() {
        if engine.config.is_loopback {
            ui.tooltip_text(format!(
                "{}\nNode A: {} -> {}\nNode B: {} -> {}",
                full,
                engine.config.local_ip,
                engine.config.peer_ip,
                engine.config.node_b_local_ip,
                engine.config.node_b_peer_ip
            ));
        } else {
            ui.tooltip_text(format!(
                "{}\nLocal: {} -> Peer: {}",
                full, engine.config.local_ip, engine.config.peer_ip
            ));
        }
    }
}

fn render_modem_tab(
    ui: &Ui,
    engine: &mut ModemEngine,
    state: &mut DashboardState,
    running: bool,
) {
    let avail_w = ui.content_region_avail()[0];
    let label_col_w = 48.0f32;
    let inline_label = |label: &str| {
        ui.align_text_to_frame_padding();
        ui.text_colored(EL_MUTED, label);
        ui.same_line_with_pos(label_col_w + 6.0);
    };

    // Modulation Preset selector.
    inline_label("Preset");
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
    inline_label("Duplex");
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

    // Audio Output (TX / Speaker) + Refresh button.
    inline_label("TX Out");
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
    let refresh_w = 58.0;
    ui.set_next_item_width((ui.content_region_avail()[0] - refresh_w - 6.0).max(60.0));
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
            engine.auto_virtual_wire_notice = None;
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
                engine.auto_virtual_wire_notice = None;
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
    if ui.button_with_size("Refresh", [refresh_w, 0.0]) {
        engine.refresh_devices();
    }

    // Audio Input (RX / Mic) selector (when using hardware audio).
    if !engine.config.virtual_wire {
        inline_label("RX In");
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

    // Live RX Input Level VU Meter (dBFS).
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

    // RX Gain + Soft AGC.
    let mut rx_gain = engine.audio_params.get_rx_gain();
    let agc_w = 50.0;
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

    // Acoustic Echo Blank holdoff (Half-Duplex Mono only).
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

    // Virtual Wire toggle (+ inline SNR slider + PSTN / Room Echo controls when active).
    let mut vwire = engine.config.virtual_wire;
    let vw_label = if vwire {
        "VWire##vw_chk"
    } else {
        "Virtual Wire (In-Memory Sim)##vw_chk"
    };
    if ui.checkbox(vw_label, &mut vwire) {
        engine.config.virtual_wire = vwire;
        if !vwire {
            engine.auto_virtual_wire_notice = None;
        }
        if running {
            if let Err(e) = engine.connect() {
                state.last_error_banner = Some(e);
            }
        }
    }
    if ui.is_item_hovered() {
        ui.tooltip_text("Built-in 48 kHz Virtual Wire channel simulator (no audio cable needed)");
    }

    if engine.config.virtual_wire {
        ui.same_line();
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

        let is_mono = engine.config.duplex.is_mono();
        let mut room_echo = engine.audio_params.get_room_echo_enabled();
        let mut pstn = engine.audio_params.get_pstn_filter();
        let pstn_lbl = if is_mono {
            if room_echo {
                "PSTN##pstn"
            } else {
                "PSTN 3.4k##pstn"
            }
        } else if avail_w >= 250.0 {
            "PSTN 300-3400 Hz##pstn"
        } else {
            "PSTN 3.4k##pstn"
        };
        if ui.checkbox(pstn_lbl, &mut pstn) {
            engine.config.pstn_filter = pstn;
            engine.audio_params.set_pstn_filter(pstn);
        }
        if ui.is_item_hovered() {
            ui.tooltip_text("Simulated 300-3400 Hz analog PSTN telephone bandpass filter");
        }

        ui.same_line();
        let mut voip_g711 = engine.audio_params.get_voip_g711();
        let voip_lbl = if is_mono && room_echo && avail_w < 315.0 {
            "G.711##voip_g711"
        } else {
            "G.711 VoIP##voip_g711"
        };
        if ui.checkbox(voip_lbl, &mut voip_g711) {
            engine.set_voip_g711(voip_g711);
        }
        if ui.is_item_hovered() {
            ui.tooltip_text("Simulated ITU-T G.711 mu-law (8 kHz) VoIP codec impairment");
        }

        if is_mono {
            ui.same_line();
            if ui.checkbox("Echo##room_echo", &mut room_echo) {
                engine.config.room_echo_enabled = room_echo;
                engine.audio_params.set_room_echo_enabled(room_echo);
            }
            if ui.is_item_hovered() {
                ui.tooltip_text("Simulated acoustic room echo path with adjustable delay");
            }
            if room_echo {
                ui.same_line();
                let mut d_ms = engine.audio_params.get_room_echo_delay_ms() as i32;
                ui.set_next_item_width(-1.0);
                if ui
                    .slider_config("##room_dly", 0, 80)
                    .display_format("%d ms")
                    .build(&mut d_ms)
                {
                    let clamped = d_ms.clamp(0, 80) as u32;
                    engine.config.room_echo_delay_ms = clamped as f32;
                    engine.audio_params.set_room_echo_delay_ms(clamped);
                }
            }
        }
    }

    // Speaker Monitor + Volume.
    let mut mon_on = engine.audio_params.get_monitor_enabled();
    if ui.checkbox("Monitor##mon_on", &mut mon_on) {
        engine.config.monitor_enabled = mon_on;
        engine.audio_params.set_monitor_enabled(mon_on);
    }
    ui.same_line();
    let mut mon_vol = engine.audio_params.get_monitor_volume() * 100.0;
    ui.set_next_item_width(-1.0);
    if ui
        .slider_config("##mon_vol", 0.0, 100.0)
        .display_format("Vol: %.0f%%")
        .build(&mut mon_vol)
    {
        engine.config.monitor_volume = mon_vol / 100.0;
        engine.audio_params.set_monitor_volume(mon_vol / 100.0);
    }

    // Handshake Protocol Style selector.
    inline_label("HShake");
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
}

fn render_net_link_tab(
    ui: &Ui,
    engine: &mut ModemEngine,
    state: &mut DashboardState,
    running: bool,
    net_check: &Result<crate::config::ValidatedNetworkConfig, String>,
) {
    let avail_w = ui.content_region_avail()[0];
    let label_col_w = 42.0f32;
    let inline_label = |label: &str| {
        ui.align_text_to_frame_padding();
        ui.text_colored(EL_MUTED, label);
        ui.same_line_with_pos(label_col_w + 6.0);
    };

    // Topology + Role (disabled while connected).
    {
        let _dis = ui.begin_disabled(running);
        inline_label("Mode");
        let is_lb = engine.config.is_loopback;
        if ui.radio_button_bool("Loopback##topo_lb", is_lb) && !is_lb {
            engine.config.is_loopback = true;
            if engine.config.local_ip.trim() == "10.66.0.2"
                && engine.config.peer_ip.trim() == "10.66.0.1"
            {
                engine.config.local_ip = "10.66.0.1".to_string();
                engine.config.peer_ip = "10.66.0.2".to_string();
            }
            state.show_node_b = true;
            engine.apply_topology_change();
            engine
                .telemetry
                .push_log("Topology -> Loopback (Node A <-> Node B)");
        }
        ui.same_line();
        if ui.radio_button_bool("Node##topo_node", !is_lb) && is_lb {
            engine.config.is_loopback = false;
            if engine.config.node_role == NodeRole::Answerer
                && engine.config.local_ip.trim() == "10.66.0.1"
                && engine.config.peer_ip.trim() == "10.66.0.2"
            {
                engine.config.local_ip = "10.66.0.2".to_string();
                engine.config.peer_ip = "10.66.0.1".to_string();
            }
            state.show_node_b = false;
            engine.apply_topology_change();
            engine.telemetry.push_log(format!(
                "Topology -> Node ({})",
                engine.config.node_role.label()
            ));
        }
        if running {
            ui.same_line();
            ui.text_colored(EL_MUTED, "(locked)");
            if ui.is_item_hovered_with_flags(ItemHoveredFlags::ALLOW_WHEN_DISABLED) {
                ui.tooltip_text("Hang up to edit topology or TUN settings");
            }
        }

        if !engine.config.is_loopback {
            inline_label("Role");
            let is_caller = engine.config.node_role == NodeRole::Caller;
            if ui.radio_button_bool("Caller##role_c", is_caller) && !is_caller {
                engine.config.node_role = NodeRole::Caller;
                if engine.config.local_ip.trim() == "10.66.0.2"
                    && engine.config.peer_ip.trim() == "10.66.0.1"
                {
                    engine.config.local_ip = "10.66.0.1".to_string();
                    engine.config.peer_ip = "10.66.0.2".to_string();
                }
                engine.apply_topology_change();
                engine.telemetry.push_log("Node role -> Caller");
            }
            ui.same_line();
            if ui.radio_button_bool("Answerer##role_a", !is_caller) && is_caller {
                engine.config.node_role = NodeRole::Answerer;
                if engine.config.local_ip.trim() == "10.66.0.1"
                    && engine.config.peer_ip.trim() == "10.66.0.2"
                {
                    engine.config.local_ip = "10.66.0.2".to_string();
                    engine.config.peer_ip = "10.66.0.1".to_string();
                }
                engine.apply_topology_change();
                engine.telemetry.push_log("Node role -> Answerer");
            }
        }
    }

    // TUN Section: No TUN (Dry-Run) + Filter Mcast, IPv4 inputs, validation + Reset, MTU.
    {
        let _dis = ui.begin_disabled(running);
        ui.checkbox("No TUN (Dry-Run)##no_tun", &mut engine.config.no_tun);
        ui.same_line();
        let mut filt = engine
            .filter_multicast
            .load(std::sync::atomic::Ordering::Relaxed);
        if ui.checkbox("Filter Mcast##filt_mc", &mut filt) {
            engine.config.filter_multicast = filt;
            engine
                .filter_multicast
                .store(filt, std::sync::atomic::Ordering::Relaxed);
        }

        let mut ip_changed = false;
        if engine.config.is_loopback {
            let prefix_w = 22.0;
            let arrow_w = 14.0;
            let start_x = ui.cursor_pos()[0];
            let pair_w = ((avail_w - prefix_w - arrow_w - 18.0) * 0.5).max(80.0);

            // Compact column header aligning directly above Local IP / Peer IP fields.
            ui.set_cursor_pos([start_x + prefix_w + 4.0, ui.cursor_pos()[1]]);
            ui.text_colored(EL_MUTED, "Local IP");
            ui.same_line_with_pos(start_x + prefix_w + 4.0 + pair_w + arrow_w + 12.0);
            ui.text_colored(EL_MUTED, "Peer IP");

            ui.align_text_to_frame_padding();
            ui.text_colored(EL_MUTED, "A:");
            ui.same_line_with_pos(start_x + prefix_w + 4.0);
            ui.set_next_item_width(pair_w);
            if ui
                .input_text("##ip_a_local", &mut engine.config.local_ip)
                .build()
            {
                sanitize_ipv4_chars(&mut engine.config.local_ip);
                ip_changed = true;
            }
            if ui.is_item_hovered_with_flags(ItemHoveredFlags::ALLOW_WHEN_DISABLED) {
                ui.tooltip_text("Node A (Caller) local TUN IPv4 address");
            }
            ui.same_line();
            ui.text_colored(EL_MUTED, "->");
            ui.same_line();
            ui.set_next_item_width(-1.0);
            if ui
                .input_text("##ip_a_peer", &mut engine.config.peer_ip)
                .build()
            {
                sanitize_ipv4_chars(&mut engine.config.peer_ip);
                ip_changed = true;
            }
            if ui.is_item_hovered_with_flags(ItemHoveredFlags::ALLOW_WHEN_DISABLED) {
                ui.tooltip_text("Node A (Caller) peer TUN IPv4 address");
            }

            ui.align_text_to_frame_padding();
            ui.text_colored(EL_MUTED, "B:");
            ui.same_line_with_pos(start_x + prefix_w + 4.0);
            ui.set_next_item_width(pair_w);
            if ui
                .input_text("##ip_b_local", &mut engine.config.node_b_local_ip)
                .build()
            {
                sanitize_ipv4_chars(&mut engine.config.node_b_local_ip);
                ip_changed = true;
            }
            if ui.is_item_hovered_with_flags(ItemHoveredFlags::ALLOW_WHEN_DISABLED) {
                ui.tooltip_text("Node B (Answerer) local TUN IPv4 address");
            }
            ui.same_line();
            ui.text_colored(EL_MUTED, "->");
            ui.same_line();
            ui.set_next_item_width(-1.0);
            if ui
                .input_text("##ip_b_peer", &mut engine.config.node_b_peer_ip)
                .build()
            {
                sanitize_ipv4_chars(&mut engine.config.node_b_peer_ip);
                ip_changed = true;
            }
            if ui.is_item_hovered_with_flags(ItemHoveredFlags::ALLOW_WHEN_DISABLED) {
                ui.tooltip_text("Node B (Answerer) peer TUN IPv4 address");
            }
        } else {
            inline_label("Local");
            ui.set_next_item_width(-1.0);
            if ui
                .input_text("##ip_local", &mut engine.config.local_ip)
                .build()
            {
                sanitize_ipv4_chars(&mut engine.config.local_ip);
                ip_changed = true;
            }
            inline_label("Peer");
            ui.set_next_item_width(-1.0);
            if ui
                .input_text("##ip_peer", &mut engine.config.peer_ip)
                .build()
            {
                sanitize_ipv4_chars(&mut engine.config.peer_ip);
                ip_changed = true;
            }
        }
        if ip_changed {
            engine.apply_topology_change();
        }

        // Inline live IPv4 validation status + [Reset] button.
        let reset_w = 48.0;
        let start_x = ui.cursor_pos()[0];
        let status_max_w = (avail_w - reset_w - 8.0).max(60.0);
        ui.align_text_to_frame_padding();
        match net_check {
            Ok(_) => {
                let lbl = if engine.config.no_tun {
                    "TUN: OK (Dry-Run)"
                } else {
                    "TUN: OK"
                };
                ui.text_colored(EL_OK_GREEN, fit_text_to_width(ui, lbl, status_max_w));
            }
            Err(err) => {
                let short = fit_text_to_width(ui, err, status_max_w);
                ui.text_colored(EL_CRIT, short);
                if ui.is_item_hovered_with_flags(ItemHoveredFlags::ALLOW_WHEN_DISABLED) {
                    ui.tooltip_text(err);
                }
            }
        }
        ui.same_line_with_pos(start_x + (avail_w - reset_w).max(60.0));
        if ui.button_with_size("Reset##ip_reset", [reset_w, 0.0]) {
            engine.reset_default_ips();
        }
        if ui.is_item_hovered_with_flags(ItemHoveredFlags::ALLOW_WHEN_DISABLED) {
            ui.tooltip_text("Reset TUN IPv4 addresses to defaults for current mode/role");
        }

        // TUN MTU drag/slider (256..=1500) + [576] [1500] quick buttons.
        inline_label("MTU");
        let btn_576_w = 36.0;
        let btn_1500_w = 42.0;
        let mtu_w = (ui.content_region_avail()[0] - btn_576_w - btn_1500_w - 12.0).max(70.0);
        let mut mtu_i32 = engine.config.mtu as i32;
        ui.set_next_item_width(mtu_w);
        if ui
            .slider_config("##mtu_slider", 256, 1500)
            .display_format("%d B")
            .build(&mut mtu_i32)
        {
            engine.config.mtu = mtu_i32.clamp(256, 1500) as u16;
        }
        ui.same_line();
        if ui.button_with_size("576##mtu_576", [btn_576_w, 0.0]) {
            engine.config.mtu = 576;
        }
        ui.same_line();
        if ui.button_with_size("1500##mtu_1500", [btn_1500_w, 0.0]) {
            engine.config.mtu = 1500;
        }
    }

    ui.separator();

    // Link Layer & Hayes section: V.42 ARQ, V.42bis, V.X2 SRA.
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
    let _dis_dc = ui.begin_disabled(!engine.config.v42_enabled);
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
    drop(_dis_dc);
    ui.same_line();
    let mut sra = engine.config.sra_enabled;
    if ui.checkbox("V.X2 SRA", &mut sra) {
        engine.set_sra_enabled(sra);
    }

    // Editable dial number + Pulse dial (ATDP) toggle + Regional tone preset (AT+GCI) on one row.
    inline_label("Dial#");
    let pulse_w = 58.0;
    let region_w = 54.0;
    let dial_w = (ui.content_region_avail()[0] - pulse_w - region_w - 12.0).max(58.0);
    ui.set_next_item_width(dial_w);
    if ui
        .input_text("##dial_num", &mut engine.config.dial_number)
        .chars_decimal(false)
        .build()
    {
        engine.config.dial_number.retain(|c| {
            c.is_ascii_digit() || matches!(c, '*' | '#' | ',' | 'A'..='D' | 'a'..='d')
        });
        if !engine.config.dial_number.is_empty() {
            state.at.last_dialed = engine.config.dial_number.clone();
        }
    }
    if ui.is_item_hovered() {
        ui.tooltip_text("Dial number (0-9, *, #, A-D; comma ',' = S8 pause)");
    }
    ui.same_line();
    if ui.checkbox("Pulse##pulse_dial", &mut engine.config.pulse_dial) {
        engine.telemetry.push_log(format!(
            "Dial mode: {}",
            if engine.config.pulse_dial {
                "Rotary Pulse (ATDP 10 PPS)"
            } else {
                "DTMF Tone (ATDT)"
            }
        ));
    }
    if ui.is_item_hovered() {
        ui.tooltip_text("10 PPS rotary pulse dialing (ATDP); unchecked = DTMF tones (ATDT)");
    }
    ui.same_line();
    ui.set_next_item_width(-1.0);
    if let Some(_cb) = ui.begin_combo("##region_gci", region_short_code(engine.config.region)) {
        for reg in RegionCode::ALL {
            let selected = reg == engine.config.region;
            if ui.selectable_config(reg.label()).selected(selected).build() && !selected {
                engine.set_region(reg);
            }
        }
    }
    if ui.is_item_hovered() {
        ui.tooltip_text(format!(
            "PSTN tone region (AT+GCI): {}",
            engine.config.region.label()
        ));
    }

    // Compact Hayes S11 (DTMF ms), S7 (Carrier Wait s), and Save (&W) / Reset (&F) profile buttons.
    let save_w = 44.0;
    let reset_w = 46.0;
    let s7_lbl_w = ui.calc_text_size("S7")[0];
    let sp_x = ui.clone_style().item_spacing[0];
    ui.align_text_to_frame_padding();
    ui.text_colored(EL_MUTED, "S11");
    ui.same_line();
    let rem_for_drags =
        (ui.content_region_avail()[0] - s7_lbl_w - save_w - reset_w - sp_x * 4.0).max(84.0);
    let s11_w = (rem_for_drags * 0.54).floor().max(46.0);
    let s7_w = (rem_for_drags - s11_w).floor().max(38.0);
    let mut s11 = engine.config.dtmf_duration_ms.clamp(40, 200) as i32;
    ui.set_next_item_width(s11_w);
    if Drag::new("##s11_ms")
        .range(40, 200)
        .speed(1.0)
        .display_format("%d ms")
        .build(ui, &mut s11)
    {
        let c = s11.clamp(40, 200) as u32;
        engine.config.dtmf_duration_ms = c;
        state.at.s_regs.s11_dtmf_ms = c as u8;
    }
    if ui.is_item_hovered() {
        ui.tooltip_text("Hayes S11: DTMF tone duration (40..200 ms)");
    }

    ui.same_line();
    ui.text_colored(EL_MUTED, "S7");
    ui.same_line();
    let mut s7 = engine.config.carrier_wait_secs.clamp(3, 90) as i32;
    ui.set_next_item_width(s7_w);
    if Drag::new("##s7_sec")
        .range(3, 90)
        .speed(0.5)
        .display_format("%d s")
        .build(ui, &mut s7)
    {
        let c = s7.clamp(3, 90) as u32;
        engine.config.carrier_wait_secs = c;
        state.at.s_regs.s7_carrier_wait_secs = c as u8;
    }
    if ui.is_item_hovered() {
        ui.tooltip_text("Hayes S7: Wait for carrier timeout (3..90 s)");
    }

    ui.same_line();
    let saved_toast = state
        .copied_hint
        .map(|(k, until)| k == "prof_save" && Instant::now() < until)
        .unwrap_or(false);
    let save_lbl = if saved_toast {
        "OK##prof_save"
    } else {
        "Save##prof_save"
    };
    if ui.button_with_size(save_lbl, [save_w, 0.0]) {
        match engine.save_profile() {
            Ok(_) => {
                state.last_error_banner = None;
                state.copied_hint = Some((
                    "prof_save",
                    Instant::now() + std::time::Duration::from_millis(1200),
                ));
            }
            Err(e) => {
                engine
                    .telemetry
                    .push_log(format!("Save profile (&W) failed: {}", e));
                state.last_error_banner = Some(e);
            }
        }
    }
    if ui.is_item_hovered() {
        let path_hint = crate::config::profile_store::resolve_profile_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "~/.config/modem-tun/profile.ini".to_string());
        ui.tooltip_text(format!("Save profile to {} (AT&W)", path_hint));
    }

    ui.same_line();
    if ui.button_with_size("Reset##prof_reset", [reset_w, 0.0]) {
        engine.reset_factory_defaults();
        state.show_node_b = engine.config.is_loopback;
        state.fft_voiceband_zoom = !engine.config.preset.is_wideband();
        state.at.last_dialed = engine.config.dial_number.clone();
        state.at.s_regs.s11_dtmf_ms = engine.config.dtmf_duration_ms.clamp(40, 200) as u8;
        state.at.s_regs.s7_carrier_wait_secs =
            engine.config.carrier_wait_secs.clamp(3, 90) as u8;
        state.at.s_regs.s8_pause_secs = engine.config.s8_pause_secs.min(60);
        state.at.s_regs.s10_carrier_loss_ds = engine.config.carrier_loss_ds;
        state.last_error_banner = None;
    }
    if ui.is_item_hovered() {
        ui.tooltip_text("Restore factory default modem & network settings (AT&F)");
    }
}

fn region_short_code(region: RegionCode) -> &'static str {
    match region {
        RegionCode::Usa => "USA",
        RegionCode::China => "CN",
        RegionCode::Europe => "EU",
        RegionCode::Uk => "UK",
        RegionCode::Japan => "JP",
    }
}

fn sanitize_ipv4_chars(s: &mut String) {
    s.retain(|c| c.is_ascii_digit() || c == '.');
    if s.len() > 15 {
        s.truncate(15);
    }
}

fn compact_ip_pair(local: &str, peer: &str) -> String {
    let l = local.trim();
    let p = peer.trim();
    let lp: Vec<&str> = l.split('.').collect();
    let pp: Vec<&str> = p.split('.').collect();
    if lp.len() == 4 && pp.len() == 4 && lp[0..3] == pp[0..3] {
        format!("{}->.{}", l, pp[3])
    } else {
        format!("{}->{}", l, p)
    }
}

fn fit_text_to_width(ui: &Ui, text: &str, max_w: f32) -> String {
    if ui.calc_text_size(text)[0] <= max_w {
        return text.to_string();
    }
    let ellipsis = "..";
    let ell_w = ui.calc_text_size(ellipsis)[0];
    let target = (max_w - ell_w).max(8.0);
    let mut out = String::new();
    for ch in text.chars() {
        let mut next = out.clone();
        next.push(ch);
        if ui.calc_text_size(&next)[0] > target {
            break;
        }
        out = next;
    }
    out.push_str(ellipsis);
    out
}

pub(super) fn render_led_strip_content(ui: &Ui, snap: &TelemetrySnapshot) {
    let now = Instant::now();
    let online = snap.link_state == LinkState::Online;
    let off_hook = !matches!(snap.link_state, LinkState::Idle | LinkState::NoCarrier);

    let draw = ui.get_window_draw_list();
    let origin = ui.cursor_screen_pos();
    let avail = ui.content_region_avail();
    let mut x = origin[0] + 6.0;
    let strip_h = avail[1].floor().max(16.0);
    let y = origin[1] + (strip_h * 0.5).clamp(8.0, 16.0);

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
            [x - 10.0, origin[1] + strip_h - 2.0],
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

    ui.dummy([avail[0].floor().max(10.0), strip_h]);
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
