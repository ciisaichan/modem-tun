//! Real-time DSP instrument plots: Auto-Triggered Oscilloscope, FFT Spectrum Analyzer,
//! and circular pixel-crisp 2D Constellation Diagram.

use imgui::Ui;

use crate::config::ModemPreset;
use crate::dsp::modem::ModemVisualSpec;
use crate::dsp::SAMPLE_RATE;
use crate::engine::ModemEngine;
use crate::telemetry::{ConstellationPoint, TelemetrySnapshot};

use super::theme::{
    draw_pixel_circle, EL_AXIS, EL_BG_GLASS, EL_BRIGHT, EL_CRIT, EL_GRID, EL_HOT, EL_MUTED,
    EL_ORANGE,
};
use super::{ConstellationSource, DashboardState, TriggerSlope};

pub(super) fn render_oscilloscope_content(ui: &Ui, snap: &TelemetrySnapshot, state: &mut DashboardState) {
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
    let plot_w = avail[0].floor().max(80.0);
    // ImGui inserts `item_spacing.y` (4 px) automatically between the two stacked waveform plots.
    let h_each = ((avail[1] - 4.0) * 0.5).floor().max(40.0);
    draw_waveform_plot(
        ui,
        &snap.wave_ch0,
        plot_w,
        h_each,
        EL_BRIGHT,
        "CH0: A -> B",
        state.osc_auto_trigger,
        state.osc_trigger_slope,
        state.osc_trigger_level,
    );
    draw_waveform_plot(
        ui,
        &snap.wave_ch1,
        plot_w,
        h_each,
        EL_ORANGE,
        "CH1: B -> A",
        state.osc_auto_trigger,
        state.osc_trigger_slope,
        state.osc_trigger_level,
    );
}

pub(super) fn render_fft_content(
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
    let (spec_low, spec_high) = state.cached_visual_specs(
        engine.config.preset,
        snap.negotiated_vx1_tier,
        snap.negotiated_vx2_profile,
    );
    draw_fft_plot(
        ui,
        &snap.fft_ch0,
        &snap.fft_ch1,
        avail[0].floor().max(80.0),
        avail[1].floor().max(60.0),
        max_hz,
        spec_low,
        spec_high,
        engine.config.preset.supports_fdd_mono(),
    );
}

pub(super) fn render_constellation_content(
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

    let color_by_sym = state.constellation_color_by_symbol;
    let (spec, _) = state.cached_visual_specs(
        engine.config.preset,
        snap.negotiated_vx1_tier,
        snap.negotiated_vx2_profile,
    );
    let avail = ui.content_region_avail();
    let footer_h = ui.text_line_height_with_spacing().ceil();
    let plot_h = (avail[1] - footer_h).floor().max(60.0);
    draw_constellation_plot(
        ui,
        &pts,
        spec,
        avail[0].floor().max(80.0),
        plot_h,
        color_by_sym,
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
    if bins.len() < 2 || width < 4.0 {
        return;
    }
    let bottom = origin[1] + height - 1.0;
    let map_y = |db: f32| (bottom - ((db.clamp(-90.0, 0.0) + 90.0) / 90.0) * (height - 6.0)).floor();

    // Downsample to at most 1 peak step per 2px column so wideband 0-24k plots (1024 bins)
    // emit ~160 crisp orthogonal segments instead of >2,000 overlapping sub-pixel line draws.
    let cols = ((width * 0.5).floor() as usize).clamp(2, bins.len());
    let step_x = width / (cols - 1).max(1) as f32;
    let peak_for_col = |c: usize| -> f32 {
        let s0 = (c * bins.len()) / cols;
        let s1 = (((c + 1) * bins.len()) / cols).max(s0 + 1).min(bins.len());
        bins[s0..s1].iter().copied().fold(-90.0f32, f32::max)
    };

    let mut prev = [origin[0].floor(), map_y(peak_for_col(0))];
    for c in 1..cols {
        let x = (origin[0] + c as f32 * step_x).floor();
        let y = map_y(peak_for_col(c));
        // Staircase orthogonal step segments (no diagonal anti-aliased slopes).
        draw.add_line(prev, [x, prev[1]], color)
            .thickness(1.0)
            .build();
        if (y - prev[1]).abs() >= 0.5 {
            draw.add_line([x, prev[1]], [x, y], color)
                .thickness(1.0)
                .build();
        }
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
