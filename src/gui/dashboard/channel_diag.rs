//! Live Channel Diagnostics window: 228-subcarrier SNR curve, 8-subband adaptive QAM
//! Bit-Loading bars (V.X2 Dynamic SRA), and AEC Echo Impulse Response (`0..53 ms`).

use imgui::Ui;

use crate::engine::ModemEngine;
use crate::telemetry::TelemetrySnapshot;

use super::theme::{EL_BG_GLASS, EL_BRIGHT, EL_CRIT, EL_GRID, EL_HOT, EL_MID, EL_MUTED, EL_ORANGE};
use super::DashboardState;

/// Real-time EL Amber Channel Diagnostics window:
/// - 228-subcarrier SNR curve (`0.38..21.66 kHz`) with QAM margin guides
/// - 8-subband adaptive QAM Bit-Loading bars (`OFF / QPSK / 16 / 64 / 256 / 1024-QAM`)
/// - Live V.X2 Dynamic SRA switch counter + AEC ERLE status
pub(super) fn render_channel_diag_content(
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
    let total_h = avail[1].max(96.0).floor();
    let has_aec_ir = !node.aec_ir_preview.is_empty();
    // ImGui automatically inserts `item_spacing.y` (4 px) between consecutive plot dummies.
    let (upper_h, lower_h, aec_h) = if has_aec_ir {
        let ah = (total_h * 0.24).floor().clamp(34.0, 60.0);
        let rem = (total_h - ah - 8.0).max(56.0);
        let uh = (rem * 0.54).floor().max(28.0);
        let lh = (rem - uh).floor().max(28.0);
        (uh, lh, ah)
    } else {
        let rem = (total_h - 4.0).max(60.0);
        let uh = (rem * 0.56).floor().max(30.0);
        let lh = (rem - uh).floor().max(30.0);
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
