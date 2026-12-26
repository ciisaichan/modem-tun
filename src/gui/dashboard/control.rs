//! Modem control sidebar (Preset, Duplex, Audio devices, VU meter, AGC, SNR/Room Echo, V.42)
//! and hardware 8-LED status rack.

use std::time::Instant;

use imgui::Ui;

use crate::config::{DuplexMode, HandshakeStyle, ModemPreset};
use crate::engine::ModemEngine;
use crate::telemetry::{LinkState, TelemetrySnapshot};

use super::theme::{EL_BG_GLASS, EL_BRIGHT, EL_CRIT, EL_GRID, EL_HOT, EL_MUTED, EL_ORANGE};
use super::DashboardState;

pub(super) fn render_controls_content(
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
        if ui.button_with_size("DIAL / CONNECT", [avail_w, 24.0]) {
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
        if ui.button_with_size("HANG UP", [avail_w, 24.0]) {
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

    // Compact aligned instrument-rack label column so every control fits cleanly without scrollbars.
    let label_col_w = 50.0f32;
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

    // Audio Output (TX / Speaker) & Input (RX / Mic) or Virtual Wire selectors.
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
    let refresh_w = 44.0;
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
        let pstn_lbl = if engine.config.duplex.is_mono() {
            "PSTN 3.4k##pstn"
        } else {
            "PSTN 300-3400 Hz Filter##pstn"
        };
        if ui.checkbox(pstn_lbl, &mut pstn) {
            engine.config.pstn_filter = pstn;
            engine.audio_params.set_pstn_filter(pstn);
        }

        if engine.config.duplex.is_mono() {
            ui.same_line();
            let mut room_echo = engine.audio_params.get_room_echo_enabled();
            if ui.checkbox("Echo##room_echo", &mut room_echo) {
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

    // Compact Monitor + Volume + Filter Mcast single row.
    let mut mon_on = engine.audio_params.get_monitor_enabled();
    if ui.checkbox("Mon##mon_on", &mut mon_on) {
        engine.config.monitor_enabled = mon_on;
        engine.audio_params.set_monitor_enabled(mon_on);
    }
    ui.same_line();
    let mcast_w = 64.0;
    let vol_w = (ui.content_region_avail()[0] - mcast_w - 6.0).max(70.0);
    let mut mon_vol = engine.audio_params.get_monitor_volume() * 100.0;
    ui.set_next_item_width(vol_w);
    if ui
        .slider_config("##mon_vol", 0.0, 100.0)
        .display_format("Vol: %.0f%%")
        .build(&mut mon_vol)
    {
        engine.config.monitor_volume = mon_vol / 100.0;
        engine.audio_params.set_monitor_volume(mon_vol / 100.0);
    }
    ui.same_line();
    let mut filt = engine
        .filter_multicast
        .load(std::sync::atomic::Ordering::Relaxed);
    if ui.checkbox("Mcast##filt_mc", &mut filt) {
        engine.config.filter_multicast = filt;
        engine
            .filter_multicast
            .store(filt, std::sync::atomic::Ordering::Relaxed);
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
    inline_label("Dial#");
    let dial_w = if !running {
        (ui.content_region_avail()[0] - 74.0).max(60.0)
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
