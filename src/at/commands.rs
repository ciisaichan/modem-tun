//! Hayes AT dialing, extended `+` modem controls, standard command-chain parser,
//! and S-register read/write handlers.

use crate::config::{DuplexMode, HandshakeStyle, ModemPreset, RegionCode};
use crate::dsp::handshake::DIAL_NUMBER;
use crate::engine::ModemEngine;
use crate::telemetry::LinkState;

use super::{preset_short_code, AtLineKind, AtMode, AtProcessor, SRegisters};

impl AtProcessor {
    pub(super) fn handle_dial_command(&mut self, rest: &str, engine: &mut ModemEngine) {
        let trimmed = rest.trim();
        let upper = trimmed.to_ascii_uppercase();
        let dial_str = if upper == "L" {
            self.last_dialed.clone()
        } else {
            let digits = if let Some(rest_p) = trimmed.strip_prefix(['P', 'p']) {
                engine.config.pulse_dial = true;
                rest_p.trim()
            } else if let Some(rest_t) = trimmed.strip_prefix(['T', 't']) {
                engine.config.pulse_dial = false;
                rest_t.trim()
            } else {
                trimmed
            };
            if digits.is_empty() {
                self.last_dialed.clone()
            } else {
                digits
                    .chars()
                    .filter_map(|c| {
                        let u = c.to_ascii_uppercase();
                        if u.is_ascii_digit()
                            || matches!(u, '*' | '#' | ',' | 'A' | 'B' | 'C' | 'D')
                        {
                            Some(u)
                        } else {
                            None
                        }
                    })
                    .collect()
            }
        };

        let effective = if dial_str.is_empty() {
            DIAL_NUMBER.to_string()
        } else {
            dial_str
        };
        self.last_dialed = effective.clone();
        engine.config.dial_number = effective.clone();
        engine.config.s8_pause_secs = self.s_regs.s8_pause_secs;
        engine.config.carrier_loss_ds = self.s_regs.s10_carrier_loss_ds;
        engine.config.dtmf_duration_ms = self.s_regs.s11_dtmf_ms as u32;
        engine.config.carrier_wait_secs = self.s_regs.s7_carrier_wait_secs as u32;

        if self.speaker_mode >= 1 {
            engine.config.monitor_enabled = true;
            engine.audio_params.set_monitor_enabled(true);
        }

        let dial_tag = if engine.config.pulse_dial {
            " | PULSE"
        } else {
            ""
        };
        self.push_line(
            AtLineKind::Info,
            format!(
                "DIALING {} ({} | {}{})...",
                effective,
                engine.config.preset.label(),
                engine.config.duplex.label(),
                dial_tag
            ),
        );
        match engine.connect() {
            Ok(()) => {
                // Synchronous instant connect when handshake is OFF.
                let snap = engine.telemetry.snapshot();
                self.sync_link_state(engine, &snap);
            }
            Err(e) => {
                self.push_line(AtLineKind::Error, format!("DIAL FAILED: {}", e));
                self.emit_no_carrier();
            }
        }
    }

    pub(super) fn handle_plus_command(&mut self, body: &str, engine: &mut ModemEngine) {
        let upper = body.trim().to_ascii_uppercase();

        // Standard ITU-T V.250 identification commands: +GMI, +GMM, +GMR.
        if let Some(arg) = upper.strip_prefix("+GMI") {
            let arg = arg.trim();
            if arg.is_empty() || arg == "?" || arg == "=?" {
                self.push_line(AtLineKind::Info, "ciisaichan & Gemini Neon");
                self.emit_ok();
            } else {
                self.emit_error();
            }
            return;
        }
        if let Some(arg) = upper.strip_prefix("+GMM") {
            let arg = arg.trim();
            if arg.is_empty() || arg == "?" || arg == "=?" {
                self.push_line(AtLineKind::Info, "MODEM-TUN IP-over-Audio");
                self.emit_ok();
            } else {
                self.emit_error();
            }
            return;
        }
        if let Some(arg) = upper.strip_prefix("+GMR") {
            let arg = arg.trim();
            if arg.is_empty() || arg == "?" || arg == "=?" {
                self.push_line(AtLineKind::Info, format!("v{}", env!("CARGO_PKG_VERSION")));
                self.emit_ok();
            } else {
                self.emit_error();
            }
            return;
        }

        // ITU-T T.35 country/region code (`AT+GCI?`, `AT+GCI=?`, `AT+GCI=<hex|name>`).
        if let Some(arg) = upper.strip_prefix("+GCI") {
            let arg = arg.trim();
            if arg.is_empty() || arg == "?" {
                self.push_line(
                    AtLineKind::Info,
                    format!(
                        "+GCI: {} ({})",
                        engine.config.region.code_hex(),
                        engine.config.region.label()
                    ),
                );
                self.emit_ok();
                return;
            }
            if arg == "=?" {
                self.push_line(AtLineKind::Info, "+GCI: (B5,26,FD,B4,00)");
                self.emit_ok();
                return;
            }
            let val = arg.strip_prefix('=').unwrap_or(arg).trim();
            if let Some(region) = RegionCode::from_str_or_hex(val) {
                engine.set_region(region);
                self.push_line(
                    AtLineKind::Info,
                    format!("+GCI: {} ({})", region.code_hex(), region.label()),
                );
                self.emit_ok();
            } else {
                self.emit_error();
            }
            return;
        }

        if let Some(arg) = upper.strip_prefix("+MS") {
            let arg = arg.trim();
            if arg.is_empty() || arg == "?" {
                self.push_line(
                    AtLineKind::Info,
                    format!(
                        "+MS: {} ({})",
                        preset_short_code(engine.config.preset),
                        engine.config.preset.label()
                    ),
                );
                self.emit_ok();
                return;
            }
            if arg == "=?" {
                self.push_line(
                    AtLineKind::Info,
                    "+MS: (BELL103/103,V21/21,BELL202/202,V22/22,V22BIS/122,V32-4800,V29/29,V32/32,VX1,VX2)",
                );
                self.emit_ok();
                return;
            }
            let val = arg.strip_prefix('=').unwrap_or(arg).trim();
            if let Some(p) = parse_preset_code(val) {
                engine.config.preset = p;
                engine.config.duplex = engine.config.duplex.normalize_for_preset(p);
                engine.telemetry.set_negotiated_vx1_tier(None);
                engine.telemetry.set_negotiated_vx2_profile(None);
                self.push_line(AtLineKind::Info, format!("Modulation -> {}", p.label()));
                self.emit_ok();
            } else {
                self.emit_error();
            }
            return;
        }

        if let Some(arg) = upper.strip_prefix("+DUP") {
            let arg = arg.trim();
            if arg.is_empty() || arg == "?" {
                self.push_line(
                    AtLineKind::Info,
                    format!("+DUP: {}", engine.config.duplex.label()),
                );
                self.emit_ok();
                return;
            }
            let val = arg.strip_prefix('=').unwrap_or(arg).trim();
            let parsed = match val {
                "STEREO" | "4W" | "SPLIT" => Some(DuplexMode::StereoSplit),
                "FDD" | "FDD-MONO" => Some(DuplexMode::FddMono),
                "HALF" | "HDX" | "MONO" => Some(DuplexMode::HalfDuplexMono),
                "AEC" | "AEC-MONO" | "2WIRE" | "FDX-AEC" => Some(DuplexMode::AecFullDuplexMono),
                _ => None,
            };
            if let Some(d) = parsed {
                let norm = d.normalize_for_preset(engine.config.preset);
                engine.config.duplex = norm;
                self.push_line(AtLineKind::Info, format!("Duplex -> {}", norm.label()));
                self.emit_ok();
            } else {
                self.emit_error();
            }
            return;
        }

        if let Some(arg) = upper.strip_prefix("+HS") {
            let arg = arg.trim();
            if arg.is_empty() || arg == "?" {
                self.push_line(
                    AtLineKind::Info,
                    format!("+HS: {}", engine.config.handshake_style.label()),
                );
                self.emit_ok();
                return;
            }
            let val = arg.strip_prefix('=').unwrap_or(arg).trim();
            let parsed = match val {
                "AUTO" | "1" => Some(HandshakeStyle::Auto),
                "V8" | "V34" | "CLASSIC" | "2" => Some(HandshakeStyle::ClassicV8V34),
                "OFF" | "0" => Some(HandshakeStyle::Off),
                _ => None,
            };
            if let Some(hs) = parsed {
                engine.config.handshake_style = hs;
                self.push_line(AtLineKind::Info, format!("Handshake -> {}", hs.label()));
                self.emit_ok();
            } else {
                self.emit_error();
            }
            return;
        }

        if let Some(arg) = upper.strip_prefix("+AEC") {
            let arg = arg.trim();
            if arg.is_empty() || arg == "?" {
                let snap = engine.telemetry.snapshot();
                let active = engine.config.duplex == DuplexMode::AecFullDuplexMono;
                self.push_line(
                    AtLineKind::Info,
                    format!(
                        "+AEC: {} | NodeA ERLE={:.1}dB Delay={:.1}ms",
                        if active { "ON (2-Wire FDX)" } else { "OFF" },
                        snap.node_a.aec_erle_db,
                        snap.node_a.aec_delay_ms
                    ),
                );
                if let Some(ref b) = snap.node_b {
                    self.push_line(
                        AtLineKind::Info,
                        format!(
                            "      NodeB ERLE={:.1}dB Delay={:.1}ms",
                            b.aec_erle_db, b.aec_delay_ms
                        ),
                    );
                }
                self.emit_ok();
                return;
            }
            let val = arg.strip_prefix('=').unwrap_or(arg).trim();
            match val {
                "1" | "ON" => {
                    let norm = DuplexMode::AecFullDuplexMono.normalize_for_preset(engine.config.preset);
                    engine.config.duplex = norm;
                    self.push_line(AtLineKind::Info, format!("Duplex -> {}", norm.label()));
                    self.emit_ok();
                }
                "0" | "OFF" => {
                    engine.config.duplex = DuplexMode::StereoSplit;
                    self.push_line(
                        AtLineKind::Info,
                        format!("Duplex -> {}", DuplexMode::StereoSplit.label()),
                    );
                    self.emit_ok();
                }
                _ => self.emit_error(),
            }
            return;
        }

        if let Some(arg) = upper.strip_prefix("+SRA") {
            let arg = arg.trim();
            if arg.is_empty() || arg == "?" {
                self.push_line(
                    AtLineKind::Info,
                    format!("+SRA: {}", u8::from(engine.config.sra_enabled)),
                );
                self.emit_ok();
                return;
            }
            let val = arg.strip_prefix('=').unwrap_or(arg).trim();
            match val {
                "0" | "OFF" => {
                    engine.config.sra_enabled = false;
                    self.push_line(AtLineKind::Info, "V.X2 Dynamic SRA -> OFF");
                    self.emit_ok();
                }
                "1" | "ON" => {
                    engine.config.sra_enabled = true;
                    self.push_line(AtLineKind::Info, "V.X2 Dynamic SRA -> ON");
                    self.emit_ok();
                }
                _ => self.emit_error(),
            }
            return;
        }

        if let Some(arg) = upper.strip_prefix("+AGC") {
            let arg = arg.trim();
            if arg.is_empty() || arg == "?" {
                self.push_line(
                    AtLineKind::Info,
                    format!("+AGC: {}", u8::from(engine.audio_params.get_rx_agc())),
                );
                self.emit_ok();
                return;
            }
            let val = arg.strip_prefix('=').unwrap_or(arg).trim();
            match val {
                "0" | "OFF" => {
                    engine.config.rx_agc = false;
                    engine.audio_params.set_rx_agc(false);
                    self.emit_ok();
                }
                "1" | "ON" => {
                    engine.config.rx_agc = true;
                    engine.audio_params.set_rx_agc(true);
                    self.emit_ok();
                }
                _ => self.emit_error(),
            }
            return;
        }

        if let Some(arg) = upper.strip_prefix("+SNR") {
            let arg = arg.trim();
            if arg.is_empty() || arg == "?" {
                self.push_line(
                    AtLineKind::Info,
                    format!("+SNR: {:.1} dB", engine.audio_params.get_snr_db()),
                );
                self.emit_ok();
                return;
            }
            let val = arg.strip_prefix('=').unwrap_or(arg).trim();
            if let Ok(db) = val.parse::<f32>() {
                let c = db.clamp(0.0, 60.0);
                engine.config.snr_db = c;
                engine.audio_params.set_snr_db(c);
                self.emit_ok();
            } else {
                self.emit_error();
            }
            return;
        }

        if let Some(arg) = upper.strip_prefix("+PSTN") {
            let arg = arg.trim();
            if arg.is_empty() || arg == "?" {
                self.push_line(
                    AtLineKind::Info,
                    format!("+PSTN: {}", u8::from(engine.audio_params.get_pstn_filter())),
                );
                self.emit_ok();
                return;
            }
            let val = arg.strip_prefix('=').unwrap_or(arg).trim();
            match val {
                "0" | "OFF" => {
                    engine.config.pstn_filter = false;
                    engine.audio_params.set_pstn_filter(false);
                    self.emit_ok();
                }
                "1" | "ON" => {
                    engine.config.pstn_filter = true;
                    engine.audio_params.set_pstn_filter(true);
                    self.emit_ok();
                }
                _ => self.emit_error(),
            }
            return;
        }

        if let Some(arg) = upper.strip_prefix("+VOIP") {
            let arg = arg.trim();
            if arg.is_empty() || arg == "?" {
                self.push_line(
                    AtLineKind::Info,
                    format!("+VOIP: {}", u8::from(engine.audio_params.get_voip_g711())),
                );
                self.emit_ok();
                return;
            }
            let val = arg.strip_prefix('=').unwrap_or(arg).trim();
            match val {
                "0" | "OFF" => {
                    engine.set_voip_g711(false);
                    self.emit_ok();
                }
                "1" | "ON" => {
                    engine.set_voip_g711(true);
                    self.emit_ok();
                }
                _ => self.emit_error(),
            }
            return;
        }

        if upper == "+TEST" {
            engine.send_test_frame(false);
            self.emit_ok();
            return;
        }
        if upper == "+BURST" {
            engine.send_constellation_burst();
            self.emit_ok();
            return;
        }

        self.emit_error();
    }

    pub(super) fn handle_standard_chain(&mut self, body: &str, engine: &mut ModemEngine) {
        let chars: Vec<char> = body.chars().collect();
        let mut i = 0usize;
        let mut suppress_final_ok = false;

        while i < chars.len() {
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            if i >= chars.len() {
                break;
            }

            let c = chars[i].to_ascii_uppercase();
            i += 1;

            match c {
                // Extended `&` commands: &F (factory reset), &W (save profile), &V (view profile), &Q (V.42 mode)
                '&' => {
                    if i >= chars.len() {
                        self.emit_error();
                        return;
                    }
                    let sub = chars[i].to_ascii_uppercase();
                    i += 1;
                    let num = parse_opt_u32(&chars, &mut i);
                    match sub {
                        'F' => {
                            self.reset_factory(engine);
                        }
                        'W' => match num.unwrap_or(0) {
                            0 => match engine.save_profile() {
                                Ok(path) => {
                                    self.push_line(
                                        AtLineKind::Info,
                                        format!("PROFILE SAVED: {}", path.display()),
                                    );
                                }
                                Err(e) => {
                                    self.push_line(
                                        AtLineKind::Error,
                                        format!("PROFILE SAVE FAILED: {}", e),
                                    );
                                    self.emit_error();
                                    return;
                                }
                            },
                            _ => {
                                self.emit_error();
                                return;
                            }
                        },
                        'V' => {
                            self.print_active_profile(engine);
                        }
                        'Q' => match num.unwrap_or(5) {
                            0 => {
                                engine.config.v42_enabled = false;
                                self.push_line(AtLineKind::Info, "V.42 Error Control -> OFF (Direct)");
                            }
                            5 => {
                                engine.config.v42_enabled = true;
                                self.push_line(AtLineKind::Info, "V.42 Error Control -> ON (LAPM ARQ)");
                            }
                            _ => {
                                self.emit_error();
                                return;
                            }
                        },
                        _ => {
                            self.emit_error();
                            return;
                        }
                    }
                }
                // Extended `%` commands: %C0 (V.42bis OFF), %C1/%C3 (V.42bis ON)
                '%' => {
                    if i >= chars.len() {
                        self.emit_error();
                        return;
                    }
                    let sub = chars[i].to_ascii_uppercase();
                    i += 1;
                    let num = parse_opt_u32(&chars, &mut i);
                    if sub == 'C' {
                        match num.unwrap_or(1) {
                            0 => {
                                engine.config.v42bis_enabled = false;
                                self.push_line(AtLineKind::Info, "V.42bis Compression -> OFF");
                            }
                            1 | 3 => {
                                engine.config.v42bis_enabled = true;
                                self.push_line(AtLineKind::Info, "V.42bis Compression -> ON (LZ77)");
                            }
                            _ => {
                                self.emit_error();
                                return;
                            }
                        }
                    } else {
                        self.emit_error();
                        return;
                    }
                }
                // Extended `\` commands (Microcom/Hayes V.42 error control alias: \N0=direct, \N3..\N5=V.42)
                '\\' => {
                    if i >= chars.len() {
                        self.emit_error();
                        return;
                    }
                    let sub = chars[i].to_ascii_uppercase();
                    i += 1;
                    let num = parse_opt_u32(&chars, &mut i);
                    if sub == 'N' {
                        match num.unwrap_or(3) {
                            0 | 1 => {
                                engine.config.v42_enabled = false;
                                self.push_line(AtLineKind::Info, "V.42 Error Control -> OFF");
                            }
                            2 | 3 | 4 | 5 => {
                                engine.config.v42_enabled = true;
                                self.push_line(AtLineKind::Info, "V.42 Error Control -> ON (LAPM ARQ)");
                            }
                            _ => {
                                self.emit_error();
                                return;
                            }
                        }
                    } else {
                        self.emit_error();
                        return;
                    }
                }
                // Soft reset (`ATZ`)
                'Z' => {
                    let _ = parse_opt_u32(&chars, &mut i);
                    self.reset_factory(engine);
                }
                // Answer (`ATA`)
                'A' => {
                    self.push_line(AtLineKind::Info, "ANSWERING LINE...");
                    match engine.connect() {
                        Ok(()) => {
                            let snap = engine.telemetry.snapshot();
                            self.sync_link_state(engine, &snap);
                            suppress_final_ok = true;
                        }
                        Err(e) => {
                            self.push_line(AtLineKind::Error, format!("ANSWER FAILED: {}", e));
                            self.emit_no_carrier();
                            return;
                        }
                    }
                }
                // Hang up (`ATH` / `ATH0`)
                'H' => {
                    let _ = parse_opt_u32(&chars, &mut i);
                    let was_online = engine.is_running();
                    engine.hang_up();
                    self.mode = AtMode::Command;
                    self.last_observed_link = LinkState::Idle;
                    if was_online {
                        self.push_line(AtLineKind::Info, "ON-HOOK (Disconnected)");
                    }
                }
                // Return to online data mode (`ATO`)
                'O' => {
                    let _ = parse_opt_u32(&chars, &mut i);
                    let snap = engine.telemetry.snapshot();
                    if snap.link_state == LinkState::Online {
                        self.mode = AtMode::OnlineData;
                        let banner = if self.verbose {
                            self.format_connect_banner_for_mode(engine, &snap)
                        } else {
                            "1".to_string()
                        };
                        self.push_line(AtLineKind::ResultConnect, banner);
                        suppress_final_ok = true;
                    } else {
                        self.emit_no_carrier();
                        return;
                    }
                }
                // Extended result code & blind-dial mode (`ATX0`..`ATX4`)
                'X' => match parse_opt_u32(&chars, &mut i).unwrap_or(0) {
                    v @ 0..=4 => {
                        self.x_result_mode = v as u8;
                    }
                    _ => {
                        self.emit_error();
                        return;
                    }
                },
                // Local echo (`ATE0`/`ATE1`)
                'E' => match parse_opt_u32(&chars, &mut i).unwrap_or(0) {
                    0 => self.echo = false,
                    1 => self.echo = true,
                    _ => {
                        self.emit_error();
                        return;
                    }
                },
                // Verbose result codes (`ATV0`/`ATV1`)
                'V' => match parse_opt_u32(&chars, &mut i).unwrap_or(0) {
                    0 => self.verbose = false,
                    1 => self.verbose = true,
                    _ => {
                        self.emit_error();
                        return;
                    }
                },
                // Quiet mode (`ATQ0`/`ATQ1`)
                'Q' => match parse_opt_u32(&chars, &mut i).unwrap_or(0) {
                    0 => self.quiet = false,
                    1 => self.quiet = true,
                    _ => {
                        self.emit_error();
                        return;
                    }
                },
                // Speaker control (`ATM0`/`ATM1`/`ATM2`)
                'M' => match parse_opt_u32(&chars, &mut i).unwrap_or(0) {
                    0 => {
                        self.speaker_mode = 0;
                        engine.config.monitor_enabled = false;
                        engine.audio_params.set_monitor_enabled(false);
                    }
                    1 => {
                        self.speaker_mode = 1;
                        let snap = engine.telemetry.snapshot();
                        let on = !matches!(snap.link_state, LinkState::Online);
                        engine.config.monitor_enabled = on;
                        engine.audio_params.set_monitor_enabled(on);
                    }
                    2 | 3 => {
                        self.speaker_mode = 2;
                        engine.config.monitor_enabled = true;
                        engine.audio_params.set_monitor_enabled(true);
                    }
                    _ => {
                        self.emit_error();
                        return;
                    }
                },
                // Speaker volume (`ATL0`..`ATL3`)
                'L' => {
                    let lvl = parse_opt_u32(&chars, &mut i).unwrap_or(1);
                    let vol = match lvl {
                        0 => 0.05,
                        1 => 0.16,
                        2 => 0.35,
                        3 => 0.65,
                        _ => {
                            self.emit_error();
                            return;
                        }
                    };
                    self.speaker_vol = lvl as u8;
                    engine.config.monitor_volume = vol;
                    engine.audio_params.set_monitor_volume(vol);
                }
                // Identification & live USRobotics-style diagnostics (`ATI0`..`ATI6`)
                'I' => {
                    let code = parse_opt_u32(&chars, &mut i).unwrap_or(0);
                    self.handle_inquiry(code, engine);
                }
                // S-Register read/write (`ATS<n>?` or `ATS<n>=<val>`)
                'S' => {
                    let Some(reg) = parse_opt_u32(&chars, &mut i) else {
                        self.emit_error();
                        return;
                    };
                    if i < chars.len() && chars[i] == '?' {
                        i += 1;
                        if let Some(val) = self.read_s_reg(reg, engine) {
                            self.push_line(AtLineKind::Info, format!("{:03}", val));
                        } else {
                            self.emit_error();
                            return;
                        }
                    } else if i < chars.len() && chars[i] == '=' {
                        i += 1;
                        let Some(val) = parse_opt_u32(&chars, &mut i) else {
                            self.emit_error();
                            return;
                        };
                        if !self.write_s_reg(reg, val, engine) {
                            self.emit_error();
                            return;
                        }
                    } else {
                        self.emit_error();
                        return;
                    }
                }
                _ => {
                    self.emit_error();
                    return;
                }
            }
        }

        if !suppress_final_ok {
            self.emit_ok();
        }
    }

    fn reset_factory(&mut self, engine: &mut ModemEngine) {
        engine.reset_factory_defaults();
        self.mode = AtMode::Command;
        self.last_observed_link = LinkState::Idle;
        self.echo = true;
        self.verbose = true;
        self.quiet = false;
        self.x_result_mode = 4;
        self.speaker_mode = if engine.config.monitor_enabled { 2 } else { 0 };
        self.speaker_vol = 1;
        self.s_regs = SRegisters::default();
        self.last_dialed = DIAL_NUMBER.to_string();
        self.push_line(AtLineKind::Info, "MODEM RESET TO FACTORY PROFILE (&F)");
    }

    pub(super) fn read_s_reg(&self, reg: u32, engine: &ModemEngine) -> Option<u8> {
        match reg {
            0 => Some(self.s_regs.s0_auto_answer),
            2 => Some(self.s_regs.s2_escape_char),
            7 => Some(self.s_regs.s7_carrier_wait_secs),
            8 => Some(self.s_regs.s8_pause_secs),
            10 => Some(self.s_regs.s10_carrier_loss_ds),
            11 => Some(self.s_regs.s11_dtmf_ms),
            12 => Some(self.s_regs.s12_guard_50ths),
            37 => Some(match engine.config.preset {
                ModemPreset::Bell103 | ModemPreset::V21 => 3,
                ModemPreset::Bell202 | ModemPreset::V22 => 5,
                ModemPreset::V22bis => 6,
                ModemPreset::V32_4800 => 7,
                ModemPreset::V29_9600 | ModemPreset::V32_9600 => 9,
                ModemPreset::Vx1HyperBand => 80,
                ModemPreset::Vx2HyperOfdm => 170,
            }),
            _ => None,
        }
    }

    fn write_s_reg(&mut self, reg: u32, val: u32, engine: &mut ModemEngine) -> bool {
        if val > 255 {
            return false;
        }
        let v = val as u8;
        match reg {
            0 => self.s_regs.s0_auto_answer = v,
            2 => self.s_regs.s2_escape_char = v,
            7 => {
                let c = v.clamp(3, 90);
                self.s_regs.s7_carrier_wait_secs = c;
                engine.config.carrier_wait_secs = c as u32;
            }
            8 => {
                let c = v.min(60);
                self.s_regs.s8_pause_secs = c;
                engine.config.s8_pause_secs = c;
            }
            10 => {
                self.s_regs.s10_carrier_loss_ds = v;
                engine.config.carrier_loss_ds = v;
            }
            11 => {
                let c = v.clamp(40, 200);
                self.s_regs.s11_dtmf_ms = c;
                engine.config.dtmf_duration_ms = c as u32;
            }
            12 => self.s_regs.s12_guard_50ths = v.max(5),
            _ => return false,
        }
        true
    }
}

fn parse_opt_u32(chars: &[char], idx: &mut usize) -> Option<u32> {
    let start = *idx;
    let mut val = 0u32;
    while *idx < chars.len() && chars[*idx].is_ascii_digit() {
        val = val
            .saturating_mul(10)
            .saturating_add(chars[*idx].to_digit(10).unwrap_or(0));
        *idx += 1;
    }
    if *idx > start {
        Some(val)
    } else {
        None
    }
}

fn parse_preset_code(s: &str) -> Option<ModemPreset> {
    match s.trim().to_ascii_uppercase().as_str() {
        "BELL103" | "B103" | "103" => Some(ModemPreset::Bell103),
        "V21" | "V.21" | "21" => Some(ModemPreset::V21),
        "BELL202" | "B202" | "202" => Some(ModemPreset::Bell202),
        "V22" | "V.22" | "22" => Some(ModemPreset::V22),
        "V22BIS" | "V.22BIS" | "122" => Some(ModemPreset::V22bis),
        "V32-4800" | "V.32-4800" | "V32_4800" => Some(ModemPreset::V32_4800),
        "V29" | "V.29" | "V29-9600" | "29" => Some(ModemPreset::V29_9600),
        "V32" | "V.32" | "V32-9600" | "V32BIS" | "32" => Some(ModemPreset::V32_9600),
        "VX1" | "V.X1" | "HYPERBAND" => Some(ModemPreset::Vx1HyperBand),
        "VX2" | "V.X2" | "HYPEROFDM" => Some(ModemPreset::Vx2HyperOfdm),
        _ => None,
    }
}
