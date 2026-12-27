//! Headless wgpu Dear ImGui UI snapshot regression tests.

use super::*;
use std::path::PathBuf;
use crate::config::{AppConfig, CliArgs, DuplexMode, ModemPreset, NodeRole, RegionCode};
use clap::Parser;
use crate::dsp::SAMPLE_RATE;
use crate::gui::dashboard::{ControlTab, LayoutPreset};
use crate::telemetry::{ConstellationPoint, LinkState};
use std::path::Path;

fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity((width as usize * 4 + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0u8); // Filter type 0 (None)
        let row_start = y * width as usize * 4;
        raw.extend_from_slice(&rgba[row_start..row_start + width as usize * 4]);
    }

    // Zlib wrapper with uncompressed DEFLATE stored blocks.
    let mut zlib = Vec::with_capacity(raw.len() + (raw.len() / 65535 + 1) * 5 + 6);
    zlib.push(0x78);
    zlib.push(0x01);
    let mut offset = 0usize;
    while offset < raw.len() {
        let chunk_len = (raw.len() - offset).min(65535);
        let is_last = offset + chunk_len >= raw.len();
        zlib.push(if is_last { 0x01 } else { 0x00 });
        let len16 = chunk_len as u16;
        zlib.extend_from_slice(&len16.to_le_bytes());
        zlib.extend_from_slice(&(!len16).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + chunk_len]);
        offset += chunk_len;
    }
    // Adler-32 checksum
    let mut s1: u32 = 1;
    let mut s2: u32 = 0;
    for &b in &raw {
        s1 = (s1 + b as u32) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    zlib.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());

    fn push_chunk(out: &mut Vec<u8>, ctype: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(ctype);
        out.extend_from_slice(data);
        let mut h = crc32fast::Hasher::new();
        h.update(ctype);
        h.update(data);
        out.extend_from_slice(&h.finalize().to_be_bytes());
    }

    let mut png = Vec::new();
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    push_chunk(&mut png, b"IHDR", &ihdr);
    push_chunk(&mut png, b"IDAT", &zlib);
    push_chunk(&mut png, b"IEND", &[]);
    png
}

fn render_dashboard_to_png(
    engine: &mut ModemEngine,
    state: &mut DashboardState,
    width: u32,
    height: u32,
    out_path: &Path,
) {
    let _imgui_guard = crate::gui::IMGUI_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut imgui = Context::create();
    imgui.set_ini_filename(None);
    {
        let io = imgui.io_mut();
        io.config_flags |= ConfigFlags::DOCKING_ENABLE;
        io.config_docking_with_shift = false;
        io.config_docking_always_tab_bar = false;
        io.display_size = [width as f32, height as f32];
        io.display_framebuffer_scale = [1.0, 1.0];
    }
    apply_el_amber_theme(imgui.style_mut());
    let _ = configure_fonts(&mut imgui, None, engine.config.system_font_fallback, 1.0);

    // Build CPU-side RGBA32 font atlas texture once.
    let (atlas_w, atlas_h, atlas_rgba) = {
        let tex = imgui.fonts().build_rgba32_texture();
        (tex.width as usize, tex.height as usize, tex.data.to_vec())
    };

    // Run 3 warm-up frames so DockBuilder commits split geometry and auto-scroll settles.
    for _ in 0..3 {
        imgui
            .io_mut()
            .update_delta_time(std::time::Duration::from_millis(16));
        let ui = imgui.frame();
        render_dashboard(ui, engine, state);
        let _ = imgui.render();
    }

    imgui
        .io_mut()
        .update_delta_time(std::time::Duration::from_millis(16));
    let ui = imgui.frame();
    render_dashboard(ui, engine, state);
    let draw_data = imgui.render();

    // Clear framebuffer with our EL dark amber-black background.
    let w = width as usize;
    let h = height as usize;
    let mut fb = vec![0u8; w * h * 4];
    for px in fb.chunks_exact_mut(4) {
        px[0] = 5;
        px[1] = 3;
        px[2] = 1;
        px[3] = 255;
    }

    // Software rasterizer for Dear ImGui's 2D textured, vertex-colored, scissor-clipped triangles.
    for draw_list in draw_data.draw_lists() {
        let vtx = draw_list.vtx_buffer();
        let idx = draw_list.idx_buffer();
        for cmd in draw_list.commands() {
            let imgui::DrawCmd::Elements { count, cmd_params } = cmd else {
                continue;
            };
            let [cx0, cy0, cx1, cy1] = cmd_params.clip_rect;
            let clip_min_x = (cx0.floor() as isize).clamp(0, w as isize) as usize;
            let clip_min_y = (cy0.floor() as isize).clamp(0, h as isize) as usize;
            let clip_max_x = (cx1.ceil() as isize).clamp(0, w as isize) as usize;
            let clip_max_y = (cy1.ceil() as isize).clamp(0, h as isize) as usize;
            if clip_min_x >= clip_max_x || clip_min_y >= clip_max_y {
                continue;
            }

            let idx_base = cmd_params.idx_offset;
            let vtx_base = cmd_params.vtx_offset;
            for tri in (0..count).step_by(3) {
                let v0 = vtx[vtx_base + idx[idx_base + tri] as usize];
                let v1 = vtx[vtx_base + idx[idx_base + tri + 1] as usize];
                let v2 = vtx[vtx_base + idx[idx_base + tri + 2] as usize];

                let min_x = v0.pos[0]
                    .min(v1.pos[0])
                    .min(v2.pos[0])
                    .floor()
                    .max(clip_min_x as f32) as usize;
                let max_x = v0.pos[0]
                    .max(v1.pos[0])
                    .max(v2.pos[0])
                    .ceil()
                    .min(clip_max_x as f32) as usize;
                let min_y = v0.pos[1]
                    .min(v1.pos[1])
                    .min(v2.pos[1])
                    .floor()
                    .max(clip_min_y as f32) as usize;
                let max_y = v0.pos[1]
                    .max(v1.pos[1])
                    .max(v2.pos[1])
                    .ceil()
                    .min(clip_max_y as f32) as usize;
                if min_x >= max_x || min_y >= max_y {
                    continue;
                }

                let edge = |ax: f32, ay: f32, bx: f32, by: f32, px: f32, py: f32| {
                    (px - ax) * (by - ay) - (py - ay) * (bx - ax)
                };
                let area = edge(
                    v0.pos[0], v0.pos[1], v1.pos[0], v1.pos[1], v2.pos[0], v2.pos[1],
                );
                if area.abs() < 1e-6 {
                    continue;
                }
                let inv_area = 1.0 / area;

                for py_i in min_y..max_y {
                    let py = py_i as f32 + 0.5;
                    for px_i in min_x..max_x {
                        let px = px_i as f32 + 0.5;
                        let w0 = edge(v1.pos[0], v1.pos[1], v2.pos[0], v2.pos[1], px, py)
                            * inv_area;
                        let w1 = edge(v2.pos[0], v2.pos[1], v0.pos[0], v0.pos[1], px, py)
                            * inv_area;
                        let w2 = 1.0 - w0 - w1;
                        if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                            continue;
                        }

                        let u = (w0 * v0.uv[0] + w1 * v1.uv[0] + w2 * v2.uv[0]).clamp(0.0, 1.0);
                        let v = (w0 * v0.uv[1] + w1 * v1.uv[1] + w2 * v2.uv[1]).clamp(0.0, 1.0);
                        let tx = ((u * atlas_w as f32) as usize).min(atlas_w - 1);
                        let ty = ((v * atlas_h as f32) as usize).min(atlas_h - 1);
                        let t_off = (ty * atlas_w + tx) * 4;

                        let cr = w0 * v0.col[0] as f32
                            + w1 * v1.col[0] as f32
                            + w2 * v2.col[0] as f32;
                        let cg = w0 * v0.col[1] as f32
                            + w1 * v1.col[1] as f32
                            + w2 * v2.col[1] as f32;
                        let cb = w0 * v0.col[2] as f32
                            + w1 * v1.col[2] as f32
                            + w2 * v2.col[2] as f32;
                        let ca = w0 * v0.col[3] as f32
                            + w1 * v1.col[3] as f32
                            + w2 * v2.col[3] as f32;

                        let sr = cr * (atlas_rgba[t_off] as f32 / 255.0);
                        let sg = cg * (atlas_rgba[t_off + 1] as f32 / 255.0);
                        let sb = cb * (atlas_rgba[t_off + 2] as f32 / 255.0);
                        let sa = (ca / 255.0) * (atlas_rgba[t_off + 3] as f32 / 255.0);
                        if sa <= 0.001 {
                            continue;
                        }

                        let p_off = (py_i * w + px_i) * 4;
                        let inv_a = 1.0 - sa;
                        fb[p_off] = (sr * sa + fb[p_off] as f32 * inv_a).clamp(0.0, 255.0) as u8;
                        fb[p_off + 1] =
                            (sg * sa + fb[p_off + 1] as f32 * inv_a).clamp(0.0, 255.0) as u8;
                        fb[p_off + 2] =
                            (sb * sa + fb[p_off + 2] as f32 * inv_a).clamp(0.0, 255.0) as u8;
                        fb[p_off + 3] = 255;
                    }
                }
            }
        }
    }

    let png = encode_png_rgba(width, height, &fb);
    std::fs::write(out_path, png).expect("Failed to write snapshot PNG");
}

fn build_populated_engine(preset: ModemPreset, duplex: DuplexMode) -> ModemEngine {
    let mut cfg = AppConfig::from_cli(CliArgs::parse_from(["modem-tun"]));
    cfg.preset = preset;
    cfg.duplex = duplex;
    cfg.virtual_wire = true;
    cfg.no_tun = true;
    let engine = ModemEngine::new(cfg);

    engine.audio_params.set_rx_rms(0, 0.24);
    engine.audio_params.set_rx_rms(1, 0.24);
    engine.telemetry.set_link_state(LinkState::Online);
    if preset == ModemPreset::Vx2HyperOfdm {
        engine
            .telemetry
            .set_negotiated_vx2_profile(Some(crate::config::Vx2Profile::turbo_48k_1024qam()));
    } else if preset == ModemPreset::Vx1HyperBand {
        engine
            .telemetry
            .set_negotiated_vx1_tier(Some(crate::config::Vx1Tier::T4Turbo80k));
    }
    engine
        .telemetry
        .set_active_backend("BlackHole 2ch (48kHz)");
    engine.telemetry.update_node(false, |n| {
        n.interface_name = "utun5".to_string();
        n.carrier_detect = true;
        n.measured_snr_db = Some(if preset == ModemPreset::Vx2HyperOfdm { 42.5 } else { 34.2 });
        if preset == ModemPreset::Vx2HyperOfdm {
            n.measured_fmax_hz = Some(21_656.0);
        } else if preset == ModemPreset::Vx1HyperBand {
            n.measured_fmax_hz = Some(19_500.0);
        }
        n.sync_locks = 42;
        n.tx_bps = if preset == ModemPreset::Vx2HyperOfdm { 164_200.0 } else { 4820.0 };
        n.rx_bps = if preset == ModemPreset::Vx2HyperOfdm { 168_900.0 } else { 9120.0 };
    });
    engine.telemetry.update_node(true, |n| {
        n.interface_name = "utun6".to_string();
        n.carrier_detect = true;
        n.measured_snr_db = Some(if preset == ModemPreset::Vx2HyperOfdm { 42.1 } else { 33.8 });
        if preset == ModemPreset::Vx2HyperOfdm {
            n.measured_fmax_hz = Some(21_656.0);
        } else if preset == ModemPreset::Vx1HyperBand {
            n.measured_fmax_hz = Some(19_500.0);
        }
        n.sync_locks = 41;
        n.tx_bps = if preset == ModemPreset::Vx2HyperOfdm { 168_900.0 } else { 9120.0 };
        n.rx_bps = if preset == ModemPreset::Vx2HyperOfdm { 164_200.0 } else { 4820.0 };
    });

    // Feed realistic modulated tones (or genuine V.X2 1024-QAM OFDM audio + constellation!).
    if preset == ModemPreset::Vx2HyperOfdm {
        use crate::dsp::framing::FLAG_IPV4;
        use crate::dsp::modem::{ModemDemodulator, ModemModulator};
        use crate::dsp::ofdm::{OfdmDemodulator, OfdmModulator};
        let prof = crate::config::Vx2Profile::turbo_48k_1024qam();
        let mut tx = OfdmModulator::new(prof);
        let mut rx = OfdmDemodulator::new(prof);
        let payload: Vec<u8> = (0..1500).map(|i| ((i * 53 + 11) & 0xFF) as u8).collect();
        let mut wave = vec![0.0f32; 128];
        wave.extend_from_slice(&tx.modulate_frame(FLAG_IPV4, &payload));
        wave.extend(std::iter::repeat_n(0.0f32, 1024));
        let demod_out = rx.process_samples(&wave);
        let mid = wave.len() / 2;
        let slice = &wave[mid.saturating_sub(1024)..(mid + 1024).min(wave.len())];
        engine.telemetry.push_waveform(0, slice);
        engine.telemetry.push_waveform(1, slice);
        engine
            .telemetry
            .update_node(false, |n| n.push_constellation(&demod_out.constellation_points));
        engine
            .telemetry
            .update_node(true, |n| n.push_constellation(&demod_out.constellation_points));
    } else {
        let spec_low = engine.visual_spec(false);
        let spec_high = engine.visual_spec(true);
        let f0 = spec_low.marker_freqs_hz[0];
        let f1 = spec_high.marker_freqs_hz[0];
        let mut ch0 = Vec::with_capacity(2048);
        let mut ch1 = Vec::with_capacity(2048);
        for n in 0..2048 {
            let t = n as f32 / SAMPLE_RATE as f32;
            ch0.push(0.62 * (std::f32::consts::TAU * f0 * t).sin());
            ch1.push(0.55 * (std::f32::consts::TAU * f1 * t).sin());
        }
        engine.telemetry.push_waveform(0, &ch0);
        engine.telemetry.push_waveform(1, &ch1);

        // Populate constellation around ideal targets.
        let mut pts = Vec::new();
        for (i, &(tx, ty, _)) in spec_low.constellation_targets.iter().enumerate() {
            for k in 0..8 {
                let jitter = ((i * 7 + k * 13) % 11) as f32 * 0.008 - 0.04;
                let jitter2 = ((i * 11 + k * 5) % 11) as f32 * 0.008 - 0.04;
                pts.push(ConstellationPoint {
                    x: tx + jitter,
                    y: ty + jitter2,
                    symbol: (i % 4) as u8,
                    evm: (jitter.hypot(jitter2) * 1.5).min(0.3),
                });
            }
        }
        engine
            .telemetry
            .update_node(false, |n| n.push_constellation(&pts));
        engine
            .telemetry
            .update_node(true, |n| n.push_constellation(&pts));
    }

    // Populate 40 packet rows so the Packets table scrolls past its viewport.
    for i in 0..40 {
        let dir = if i % 2 == 0 { "A -> B" } else { "B -> A" };
        let ok = i != 17;
        engine.telemetry.record_packet(
            dir,
            if ok { "TCP" } else { "CRC-ERR" },
            if ok {
                format!("10.66.1.1:8080 -> 10.66.0.1:50535 seq={}", i * 512)
            } else {
                "Corrupted frame".to_string()
            },
            if i % 2 == 0 { 72 } else { 576 },
            if i % 2 == 0 { 93.0 } else { 513.0 },
            ok,
        );
        engine
            .telemetry
            .update_node(i % 2 == 1, |n| n.record_tx(576));
        engine
            .telemetry
            .update_node(i % 2 == 0, |n| n.record_rx_ok(576));
    }

    for i in 0..18 {
        engine
            .telemetry
            .push_log(format!("[{:02}] Modem link active ({})", i, preset.label()));
    }
    engine
}

#[test]
fn dump_ui_snapshots_when_requested() {
    let Ok(dir) = std::env::var("MODEM_TUN_DUMP_UI_DIR") else {
        return;
    };
    let dir_path = PathBuf::from(dir);
    std::fs::create_dir_all(&dir_path).unwrap();

    let cases: &[(&str, ModemPreset, DuplexMode, u32, u32, bool, bool, Option<LayoutPreset>)] = &[
        ("01_v21_default.png", ModemPreset::V21, DuplexMode::FddMono, 1420, 900, true, false, None),
        ("02_bell103_default.png", ModemPreset::Bell103, DuplexMode::FddMono, 1420, 900, true, false, None),
        ("03_v32_9600_default.png", ModemPreset::V32_9600, DuplexMode::StereoSplit, 1420, 900, true, false, None),
        ("04_v21_24k_narrow_help.png", ModemPreset::V21, DuplexMode::FddMono, 1024, 680, false, true, None),
        ("05_v29_signal_focus.png", ModemPreset::V29_9600, DuplexMode::StereoSplit, 1420, 900, true, false, Some(LayoutPreset::SignalAnalyzerFocus)),
        ("06_v21_24k_fft_zoomout.png", ModemPreset::V21, DuplexMode::FddMono, 1420, 900, false, false, None),
        ("07_vx1_80k_default.png", ModemPreset::Vx1HyperBand, DuplexMode::StereoSplit, 1420, 900, false, false, None),
        ("08_half_duplex_mono_help.png", ModemPreset::Vx1HyperBand, DuplexMode::HalfDuplexMono, 1420, 900, false, true, None),
        ("10_vx2_1024qam_ofdm.png", ModemPreset::Vx2HyperOfdm, DuplexMode::StereoSplit, 1420, 900, false, false, None),
    ];

    for &(fname, preset, duplex, w, h, fft_zoom, show_help, layout_override) in cases {
        let mut engine = build_populated_engine(preset, duplex);
        let mut state = DashboardState::default();
        state.fft_voiceband_zoom = fft_zoom;
        state.show_help = show_help;
        if let Some(lp) = layout_override {
            state.layout_initialized = true;
            state.pending_layout_reset = Some(lp);
        }
        render_dashboard_to_png(&mut engine, &mut state, w, h, &dir_path.join(fname));
    }

    // Verify localized CJK audio device names render cleanly with system font fallback.
    let mut cjk_engine = build_populated_engine(ModemPreset::V29_9600, DuplexMode::HalfDuplexMono);
    cjk_engine.config.virtual_wire = false;
    cjk_engine.config.preferred_output_device = Some("MacBook Pro 扬声器".to_string());
    cjk_engine.config.preferred_input_device = Some("MacBook Pro 麦克风".to_string());
    let mut cjk_state = DashboardState::default();
    render_dashboard_to_png(
        &mut cjk_engine,
        &mut cjk_state,
        1420,
        900,
        &dir_path.join("09_cjk_device_fallback.png"),
    );

    // Verify About window layout & credits rendering.
    let mut about_engine = build_populated_engine(ModemPreset::Vx2HyperOfdm, DuplexMode::StereoSplit);
    let mut about_state = DashboardState::default();
    about_state.fft_voiceband_zoom = false;
    about_state.show_about = true;
    render_dashboard_to_png(
        &mut about_engine,
        &mut about_state,
        1420,
        900,
        &dir_path.join("11_about_window.png"),
    );

    // Verify AT Terminal + V.42 LAPM/V.42bis EC/DC LED rack rendering.
    let mut at_engine = build_populated_engine(ModemPreset::Vx1HyperBand, DuplexMode::StereoSplit);
    at_engine.telemetry.set_v42_mode(true, true);
    at_engine.telemetry.update_node(false, |n| {
        n.record_v42_comp_stats(576, 210, true);
        n.record_v42_retransmit();
    });
    at_engine.telemetry.update_node(true, |n| {
        n.record_v42_comp_stats(576, 224, true);
    });
    let mut at_state = DashboardState::default();
    at_state.fft_voiceband_zoom = false;
    at_state.show_at_terminal = true;
        at_state.show_logs = false; // Show AT Terminal tab foregrounded for clear inspection!
    at_state.at.execute_line("AT&Q5 %C1", &mut at_engine);
    at_state.at.execute_line("AT&V", &mut at_engine);
    at_state.at.execute_line("ATI6", &mut at_engine);
    render_dashboard_to_png(
        &mut at_engine,
        &mut at_state,
        1420,
        900,
        &dir_path.join("12_at_terminal_v42_leds.png"),
    );

    // Verify Channel Diagnostics window (228-bin SNR curve + 8-subband QAM Bit-Loading + SRA).
    let mut diag_engine = build_populated_engine(ModemPreset::Vx2HyperOfdm, DuplexMode::StereoSplit);
    let mix_prof = crate::config::Vx2Profile {
        subband_bits: [10, 10, 10, 10, 8, 6, 4, 0],
        ldpc_rate: crate::config::LdpcRate::Rate5_6,
        cp_len: 32,
    };
    diag_engine.telemetry.set_negotiated_vx2_profile(Some(mix_prof));
    let snrs = [44.0, 41.2, 39.5, 36.8, 32.1, 25.4, 18.2, 8.0];
    let bins: Vec<f32> = (0..228)
        .map(|i| {
            let f = i as f32 / 227.0;
            (45.0 - 36.0 * f * f + (i as f32 * 0.25).sin() * 1.4).clamp(4.0, 50.0)
        })
        .collect();
    diag_engine.telemetry.update_node(false, |n| {
        n.rx_vx2_profile = Some(mix_prof);
        n.tx_vx2_profile = Some(mix_prof);
        n.subband_snr_db = snrs;
        n.bin_snr_db = bins;
        n.sra_switches = 3;
        n.aec_erle_db = 44.6;
        n.aec_delay_ms = 21.0;
        n.aec_ir_preview = (0..64)
            .map(|i| match i {
                1 => 1.0,
                3 => 0.42,
                6 => 0.28,
                10 => 0.19,
                16 => 0.14,
                22 => 0.09,
                _ => (0.12 * (-(i as f32) / 14.0).exp()).max(0.01),
            })
            .collect();
    });
    let mut diag_state = DashboardState::default();
    diag_state.fft_voiceband_zoom = false;
    diag_state.show_channel_diag = true;
        diag_state.show_fft = false; // Bring Channel Diag tab to foreground for clear inspection!
    render_dashboard_to_png(
        &mut diag_engine,
        &mut diag_state,
        1420,
        900,
        &dir_path.join("13_channel_diag_sra.png"),
    );

    // (a) Default Modem tab with auto-Virtual-Wire notice banner visible.
    {
        let mut vw_engine = build_populated_engine(ModemPreset::V29_9600, DuplexMode::StereoSplit);
        vw_engine.config.virtual_wire = true;
        vw_engine.auto_virtual_wire_notice = Some(
            "No virtual audio cable detected (BlackHole / VB-Cable / null-sink); using built-in Virtual Wire."
                .to_string(),
        );
        let mut vw_state = DashboardState::default();
        vw_state.requested_control_tab = Some(ControlTab::Modem);
        render_dashboard_to_png(
            &mut vw_engine,
            &mut vw_state,
            1420,
            900,
            &dir_path.join("14_modem_tab_auto_vw_notice.png"),
        );
    }

    // (b) Net & Link tab in Loopback mode (with Node A & Node B IPv4 pairs + MTU + V.42/SRA + S11/S7).
    {
        let mut lb_engine = build_populated_engine(ModemPreset::Vx2HyperOfdm, DuplexMode::StereoSplit);
        lb_engine.config.virtual_wire = true;
        lb_engine.config.mtu = 1500;
        let mut lb_state = DashboardState::default();
        lb_state.fft_voiceband_zoom = false;
        lb_state.requested_control_tab = Some(ControlTab::NetAndLink);
        render_dashboard_to_png(
            &mut lb_engine,
            &mut lb_state,
            1420,
            900,
            &dir_path.join("15_net_link_tab_loopback.png"),
        );
    }

    // (c) Net & Link tab in Node (Answerer) mode (Role selector, Local/Peer IPs, Node B hidden).
    {
        let mut node_engine = build_populated_engine(ModemPreset::V22bis, DuplexMode::FddMono);
        node_engine.config.is_loopback = false;
        node_engine.config.node_role = NodeRole::Answerer;
        node_engine.config.local_ip = "10.66.0.2".to_string();
        node_engine.config.peer_ip = "10.66.0.1".to_string();
        node_engine.config.no_tun = false;
        node_engine.config.virtual_wire = false;
        node_engine.apply_topology_change();
        node_engine.telemetry.set_link_state(LinkState::Online);
        let spec_v22 = node_engine.visual_spec(true);
        let mut v22_pts = Vec::new();
        for (i, &(tx, ty, _)) in spec_v22.constellation_targets.iter().enumerate() {
            for k in 0..8 {
                let j1 = ((i * 7 + k * 13) % 11) as f32 * 0.006 - 0.03;
                let j2 = ((i * 11 + k * 5) % 11) as f32 * 0.006 - 0.03;
                v22_pts.push(ConstellationPoint {
                    x: tx + j1,
                    y: ty + j2,
                    symbol: (i % 16) as u8,
                    evm: (j1.hypot(j2) * 1.4).min(0.25),
                });
            }
        }
        node_engine.telemetry.update_node(false, |n| {
            n.interface_name = "utun5".to_string();
            n.carrier_detect = true;
            n.tx_bps = 2400.0;
            n.rx_bps = 2400.0;
            n.sync_locks = 18;
            n.record_tx(576);
            n.record_rx_ok(576);
            n.push_constellation(&v22_pts);
        });
        let mut node_state = DashboardState::default();
        node_state.show_node_b = false;
        node_state.requested_control_tab = Some(ControlTab::NetAndLink);
        render_dashboard_to_png(
            &mut node_engine,
            &mut node_state,
            1420,
            900,
            &dir_path.join("16_net_link_tab_node_answerer.png"),
        );
    }

    // (d) Modem tab with Virtual Wire PSTN 300-3400 Hz + G.711 VoIP both checked (plus XRUN badge check).
    {
        let mut voip_engine = build_populated_engine(ModemPreset::V22bis, DuplexMode::StereoSplit);
        voip_engine.config.virtual_wire = true;
        voip_engine.config.pstn_filter = true;
        voip_engine.audio_params.set_pstn_filter(true);
        voip_engine.set_voip_g711(true);
        let mut voip_state = DashboardState::default();
        voip_state.requested_control_tab = Some(ControlTab::Modem);
        render_dashboard_to_png(
            &mut voip_engine,
            &mut voip_state,
            1420,
            900,
            &dir_path.join("17_modem_tab_voip_g711.png"),
        );
    }

    // (e) Net & Link tab in Loopback mode showcasing Region (+GCI), Pulse (ATDP), and Save/Reset profile controls.
    {
        let mut prof_engine =
            build_populated_engine(ModemPreset::Vx2HyperOfdm, DuplexMode::StereoSplit);
        prof_engine.config.virtual_wire = true;
        prof_engine.config.mtu = 1500;
        prof_engine.config.pulse_dial = true;
        prof_engine.set_region(RegionCode::China);
        prof_engine.telemetry.set_audio_xruns(2, 1);
        let mut prof_state = DashboardState::default();
        prof_state.fft_voiceband_zoom = false;
        prof_state.requested_control_tab = Some(ControlTab::NetAndLink);
        render_dashboard_to_png(
            &mut prof_engine,
            &mut prof_state,
            1420,
            900,
            &dir_path.join("18_net_link_region_pulse_profile.png"),
        );
    }
}

#[test]
fn default_dashboard_hides_channel_diag_and_at_terminal() {
    let st = DashboardState::default();
    assert!(!st.show_channel_diag, "Channel Diag must be hidden by default");
    assert!(!st.show_at_terminal, "AT Terminal must be hidden by default");
    assert!(st.show_control && st.show_osc && st.show_fft && st.show_constellation);
    assert!(st.show_packets && st.show_logs);
}

fn measure_window_scrolls(
    engine: &mut ModemEngine,
    state: &mut DashboardState,
    width: u32,
    height: u32,
) -> Vec<(&'static str, f32, f32)> {
    let _imgui_guard = crate::gui::IMGUI_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut imgui = Context::create();
    imgui.set_ini_filename(None);
    {
        let io = imgui.io_mut();
        io.config_flags |= ConfigFlags::DOCKING_ENABLE;
        io.config_docking_with_shift = false;
        io.config_docking_always_tab_bar = false;
        io.display_size = [width as f32, height as f32];
        io.display_framebuffer_scale = [1.0, 1.0];
    }
    apply_el_amber_theme(imgui.style_mut());
    let _ = configure_fonts(&mut imgui, None, false, 1.0);
    let _ = imgui.fonts().build_rgba32_texture();

    // Run 5 frames so DockBuilder commits split geometry AND Dear ImGui updates ScrollMax cleanly.
    for _ in 0..5 {
        imgui
            .io_mut()
            .update_delta_time(std::time::Duration::from_millis(16));
        let ui = imgui.frame();
        render_dashboard(ui, engine, state);
        let _ = imgui.render();
    }
    state.test_window_scroll_max.clone()
}

#[test]
fn default_layout_has_no_unintended_scrollbars() {
    let cases = [
        ("1420x900 RealAudio V29 Stereo", 1420, 900, ModemPreset::V29_9600, DuplexMode::StereoSplit, false, false, false, false),
        ("1420x900 RealAudio VX1 HalfDuplex", 1420, 900, ModemPreset::Vx1HyperBand, DuplexMode::HalfDuplexMono, false, false, false, false),
        ("1420x900 VirtualWire V29 Stereo PSTN+G711", 1420, 900, ModemPreset::V29_9600, DuplexMode::StereoSplit, true, false, false, true),
        ("1420x900 VirtualWire V29 + AutoNotice + PSTN+G711", 1420, 900, ModemPreset::V29_9600, DuplexMode::StereoSplit, true, false, true, true),
        ("1420x900 VirtualWire VX1 HalfDuplex+PSTN+G711+Echo+AutoNotice", 1420, 900, ModemPreset::Vx1HyperBand, DuplexMode::HalfDuplexMono, true, true, true, true),
        ("1420x900 VirtualWire V21 FddMono+PSTN+G711+Echo", 1420, 900, ModemPreset::V21, DuplexMode::FddMono, true, true, false, true),
        ("1280x800 RealAudio V29 Stereo (Laptop)", 1280, 800, ModemPreset::V29_9600, DuplexMode::StereoSplit, false, false, false, false),
        ("1280x800 RealAudio VX1 HalfDuplex (Laptop)", 1280, 800, ModemPreset::Vx1HyperBand, DuplexMode::HalfDuplexMono, false, false, false, false),
        ("1280x800 VirtualWire V29 + PSTN+G711 + AutoNotice (Laptop)", 1280, 800, ModemPreset::V29_9600, DuplexMode::StereoSplit, true, false, true, true),
        ("1280x800 VirtualWire VX1 HalfDuplex+PSTN+G711+Echo+AutoNotice (Laptop)", 1280, 800, ModemPreset::Vx1HyperBand, DuplexMode::HalfDuplexMono, true, true, true, true),
    ];

    let mut failures = Vec::new();
    for (label, w, h, preset, duplex, vwire, room_echo, auto_notice, pstn_voip) in cases {
        let mut engine = build_populated_engine(preset, duplex);
        engine.config.virtual_wire = vwire;
        engine.config.pstn_filter = pstn_voip;
        engine.audio_params.set_pstn_filter(pstn_voip);
        engine.set_voip_g711(pstn_voip);
        engine.config.room_echo_enabled = room_echo;
        engine.audio_params.set_room_echo_enabled(room_echo);
        engine.auto_virtual_wire_notice = if auto_notice {
            Some(
                "No virtual audio cable detected (BlackHole / VB-Cable / null-sink); using built-in Virtual Wire."
                    .to_string(),
            )
        } else {
            None
        };
        let mut state = DashboardState::default();
        let scrolls = measure_window_scrolls(&mut engine, &mut state, w, h);
        for (win, sx, sy) in scrolls {
            if sx > 0.5 || sy > 0.5 {
                let msg = format!("[{}] window '{}' has scrollbar: scroll_max=({:.1}, {:.1})", label, win, sx, sy);
                println!("OVERFLOW: {}", msg);
                failures.push(msg);
            }
        }
    }

    // Also audit optional windows (Channel Diag with AEC IR, AT Terminal, About, Help, Signal Focus layout).
    {
        let mut engine = build_populated_engine(ModemPreset::Vx2HyperOfdm, DuplexMode::AecFullDuplexMono);
        engine.config.virtual_wire = false;
        engine.telemetry.update_node(false, |n| {
            n.aec_erle_db = 44.0;
            n.aec_delay_ms = 21.0;
            n.aec_ir_preview = vec![0.3; 64];
            n.bin_snr_db = vec![38.0; 228];
        });
        let mut state = DashboardState::default();
        state.show_channel_diag = true;
        state.show_fft = false;
        state.show_at_terminal = true;
        state.show_logs = false;
        state.show_about = true;
        state.show_help = true;
        let scrolls = measure_window_scrolls(&mut engine, &mut state, 1420, 900);
        for (win, sx, sy) in scrolls {
            if sx > 0.5 || sy > 0.5 {
                let msg = format!("[1420x900 Diag+AT+About+Help] window '{}' has scrollbar: scroll_max=({:.1}, {:.1})", win, sx, sy);
                println!("OVERFLOW: {}", msg);
                failures.push(msg);
            }
        }
    }
    {
        let mut engine = build_populated_engine(ModemPreset::V29_9600, DuplexMode::StereoSplit);
        engine.config.virtual_wire = false;
        let mut state = DashboardState::default();
        state.pending_layout_reset = Some(LayoutPreset::SignalAnalyzerFocus);
        let scrolls = measure_window_scrolls(&mut engine, &mut state, 1420, 900);
        for (win, sx, sy) in scrolls {
            if sx > 0.5 || sy > 0.5 {
                let msg = format!("[1420x900 SignalFocus] window '{}' has scrollbar: scroll_max=({:.1}, {:.1})", win, sx, sy);
                println!("OVERFLOW: {}", msg);
                failures.push(msg);
            }
        }
    }

    assert!(
        failures.is_empty(),
        "Detected unintended scrollbars in default layouts:\n{}",
        failures.join("\n")
    );
}

#[test]
fn control_net_link_tab_has_no_unintended_scrollbars() {
    let cases = [
        ("1420x900 Net&Link Loopback", 1420, 900, ModemPreset::Vx2HyperOfdm, true, NodeRole::Caller, false, false),
        ("1420x900 Net&Link Loopback+AutoNotice", 1420, 900, ModemPreset::Vx2HyperOfdm, true, NodeRole::Caller, true, false),
        ("1420x900 Net&Link Node Caller", 1420, 900, ModemPreset::Vx2HyperOfdm, false, NodeRole::Caller, false, false),
        ("1420x900 Net&Link Node Answerer+BadIP", 1420, 900, ModemPreset::Vx2HyperOfdm, false, NodeRole::Answerer, true, true),
        ("1280x800 Net&Link Loopback (Laptop)", 1280, 800, ModemPreset::V29_9600, true, NodeRole::Caller, false, false),
        ("1280x800 Net&Link Loopback+AutoNotice (Laptop)", 1280, 800, ModemPreset::V29_9600, true, NodeRole::Caller, true, false),
        ("1280x800 Net&Link Node Caller (Laptop)", 1280, 800, ModemPreset::V29_9600, false, NodeRole::Caller, false, false),
        ("1280x800 Net&Link Node Answerer+AutoNotice+BadIP (Laptop)", 1280, 800, ModemPreset::V29_9600, false, NodeRole::Answerer, true, true),
    ];

    let mut failures = Vec::new();
    for (label, w, h, preset, is_loopback, role, auto_notice, bad_ip) in cases {
        let mut engine = build_populated_engine(preset, DuplexMode::StereoSplit);
        engine.config.is_loopback = is_loopback;
        engine.config.node_role = role;
        engine.config.virtual_wire = auto_notice;
        engine.config.no_tun = false;
        if !is_loopback && role == NodeRole::Answerer {
            engine.config.local_ip = "10.66.0.2".to_string();
            engine.config.peer_ip = "10.66.0.1".to_string();
        }
        if bad_ip {
            engine.config.peer_ip = engine.config.local_ip.clone();
        }
        engine.auto_virtual_wire_notice = if auto_notice {
            Some(
                "No virtual audio cable detected (BlackHole / VB-Cable / null-sink); using built-in Virtual Wire."
                    .to_string(),
            )
        } else {
            None
        };
        engine.apply_topology_change();

        let mut state = DashboardState::default();
        state.fft_voiceband_zoom = !preset.is_wideband();
        state.show_node_b = is_loopback;
        state.requested_control_tab = Some(ControlTab::NetAndLink);
        let scrolls = measure_window_scrolls(&mut engine, &mut state, w, h);
        for (win, sx, sy) in scrolls {
            if sx > 0.5 || sy > 0.5 {
                let msg = format!(
                    "[{}] window '{}' has scrollbar: scroll_max=({:.1}, {:.1})",
                    label, win, sx, sy
                );
                println!("OVERFLOW: {}", msg);
                failures.push(msg);
            }
        }
    }

    // Verify running state (HANG UP + Test / Burst x4 / Redial + AutoNotice) at tight 1280x800 on BOTH tabs.
    for (tab_lbl, tab) in [
        ("1280x800 Running Modem+HalfDuplex+Echo+AutoNotice", ControlTab::Modem),
        ("1280x800 Running Net&Link+Loopback+AutoNotice", ControlTab::NetAndLink),
    ] {
        let mut engine = build_populated_engine(ModemPreset::V29_9600, DuplexMode::HalfDuplexMono);
        engine.config.virtual_wire = true;
        engine.config.no_tun = true;
        engine.config.handshake_style = crate::config::HandshakeStyle::Off;
        engine.config.pstn_filter = true;
        engine.audio_params.set_pstn_filter(true);
        engine.set_voip_g711(true);
        engine.config.pulse_dial = true;
        engine.set_region(RegionCode::China);
        engine.config.room_echo_enabled = true;
        engine.audio_params.set_room_echo_enabled(true);
        engine.auto_virtual_wire_notice = Some(
            "No virtual audio cable detected (BlackHole / VB-Cable / null-sink); using built-in Virtual Wire."
                .to_string(),
        );
        engine.connect().expect("virtual wire dry-run connect");
        let mut state = DashboardState::default();
        state.requested_control_tab = Some(tab);
        let scrolls = measure_window_scrolls(&mut engine, &mut state, 1280, 800);
        engine.hang_up();
        for (win, sx, sy) in scrolls {
            if sx > 0.5 || sy > 0.5 {
                let msg = format!(
                    "[{}] window '{}' has scrollbar: scroll_max=({:.1}, {:.1})",
                    tab_lbl, win, sx, sy
                );
                println!("OVERFLOW: {}", msg);
                failures.push(msg);
            }
        }
    }

    assert!(
        failures.is_empty(),
        "Detected unintended scrollbars in Net & Link tab:\n{}",
        failures.join("\n")
    );
}

#[test]
fn topology_switch_loopback_to_node_and_back_updates_windows() {
    let _imgui_guard = crate::gui::IMGUI_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut imgui = Context::create();
    imgui.set_ini_filename(None);
    {
        let io = imgui.io_mut();
        io.config_flags |= ConfigFlags::DOCKING_ENABLE;
        io.config_docking_with_shift = false;
        io.config_docking_always_tab_bar = false;
        io.display_size = [1420.0, 900.0];
        io.display_framebuffer_scale = [1.0, 1.0];
    }
    apply_el_amber_theme(imgui.style_mut());
    let _ = configure_fonts(&mut imgui, None, false, 1.0);
    let _ = imgui.fonts().build_rgba32_texture();

    let mut engine = build_populated_engine(ModemPreset::V29_9600, DuplexMode::StereoSplit);
    let mut state = DashboardState::default();
    state.requested_control_tab = Some(ControlTab::NetAndLink);

    let mut step_frames = |eng: &mut ModemEngine, st: &mut DashboardState| {
        for _ in 0..4 {
            imgui
                .io_mut()
                .update_delta_time(std::time::Duration::from_millis(16));
            let ui = imgui.frame();
            render_dashboard(ui, eng, st);
            let _ = imgui.render();
        }
        st.test_window_scroll_max.clone()
    };

    // 1. Start in Loopback: Node A (Caller) and Node B (Answerer) both visible and docked cleanly.
    let s1 = step_frames(&mut engine, &mut state);
    assert!(
        s1.iter().any(|(w, _, _)| *w == "Node A (Caller)###node_a"),
        "Expected Loopback Node A title, got: {:?}",
        s1
    );
    assert!(
        s1.iter().any(|(w, _, _)| *w == "Node B (Answerer)###node_b"),
        "Expected Loopback Node B visible, got: {:?}",
        s1
    );
    for (win, sx, sy) in &s1 {
        assert!(
            *sx <= 0.5 && *sy <= 0.5,
            "Unexpected scrollbar in Loopback phase for '{}': ({:.1}, {:.1})",
            win,
            sx,
            sy
        );
    }

    // 2. Switch live to Node (Answerer): Node A title becomes Local (Answerer), Node B hidden.
    engine.config.is_loopback = false;
    engine.config.node_role = NodeRole::Answerer;
    engine.config.local_ip = "10.66.0.2".to_string();
    engine.config.peer_ip = "10.66.0.1".to_string();
    state.show_node_b = false;
    engine.apply_topology_change();

    let s2 = step_frames(&mut engine, &mut state);
    assert!(
        s2.iter().any(|(w, _, _)| *w == "Local (Answerer)###node_a"),
        "Expected Node Answerer title, got: {:?}",
        s2
    );
    assert!(
        !s2.iter().any(|(w, _, _)| *w == "Node B (Answerer)###node_b"),
        "Expected Node B hidden in Node mode, got: {:?}",
        s2
    );
    for (win, sx, sy) in &s2 {
        assert!(
            *sx <= 0.5 && *sy <= 0.5,
            "Unexpected scrollbar in Node (Answerer) phase for '{}': ({:.1}, {:.1})",
            win,
            sx,
            sy
        );
    }

    // 3. Switch live to Node (Caller) to verify Caller title as well.
    engine.config.node_role = NodeRole::Caller;
    engine.config.local_ip = "10.66.0.1".to_string();
    engine.config.peer_ip = "10.66.0.2".to_string();
    engine.apply_topology_change();
    let s3 = step_frames(&mut engine, &mut state);
    assert!(
        s3.iter().any(|(w, _, _)| *w == "Local (Caller)###node_a"),
        "Expected Node Caller title, got: {:?}",
        s3
    );

    // 4. Switch live back to Loopback: Node A title restores, Node B re-appears cleanly docked.
    engine.config.is_loopback = true;
    state.show_node_b = true;
    engine.apply_topology_change();

    let s4 = step_frames(&mut engine, &mut state);
    assert!(
        s4.iter().any(|(w, _, _)| *w == "Node A (Caller)###node_a"),
        "Expected restored Loopback Node A title, got: {:?}",
        s4
    );
    assert!(
        s4.iter().any(|(w, _, _)| *w == "Node B (Answerer)###node_b"),
        "Expected restored Loopback Node B visible, got: {:?}",
        s4
    );
    for (win, sx, sy) in &s4 {
        assert!(
            *sx <= 0.5 && *sy <= 0.5,
            "Unexpected scrollbar after switching back to Loopback for '{}': ({:.1}, {:.1})",
            win,
            sx,
            sy
        );
    }
}
