//! Authentic Hayes / ITU-T V.250 AT Command Processor & S-Register bank for `modem-tun`.
//!
//! Operates directly against the live [`ModemEngine`], supporting classic dial-up command lines
//! (including chained commands such as `ATZ E1 V1 M1 L2 &Q5 %C1`), `ATDT <number>` DTMF dialing,
//! `+++` online escape / `ATO` return-to-online, `ATS<n>?` / `ATS<n>=<v>` S-registers,
//! USRobotics-style `ATI6` live link diagnostics, `AT&V` profile dumps, and asynchronous
//! `CONNECT` / `NO CARRIER` / `RING` result codes.

use std::collections::VecDeque;

use crate::config::{DuplexMode, HandshakeStyle, ModemPreset};
use crate::dsp::handshake::DIAL_NUMBER;
use crate::engine::ModemEngine;
use crate::telemetry::{LinkState, TelemetrySnapshot};

const MAX_TERMINAL_LINES: usize = 400;
const MAX_CMD_HISTORY: usize = 64;

/// Visual line styling class inside the EL Amber AT Terminal window.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AtLineKind {
    Banner,
    Command,
    Ok,
    Info,
    ResultConnect,
    Error,
}

#[derive(Clone, Debug)]
pub struct AtTerminalLine {
    pub kind: AtLineKind,
    pub text: String,
}

/// Current DTE/DCE Hayes terminal operating mode.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AtMode {
    /// Modem accepts AT commands (`IDLE`, `NO CARRIER`, or `WAITING`).
    Command,
    /// Carrier locked and passing IP/data frames (`+++` escapes to OnlineCommand without hanging up).
    OnlineData,
    /// Escaped from an active `ONLINE` call via `+++`; `ATO` returns online, `ATH` hangs up.
    OnlineCommand,
}

impl AtMode {
    pub fn label(self) -> &'static str {
        match self {
            AtMode::Command => "CMD",
            AtMode::OnlineData => "ONLINE",
            AtMode::OnlineCommand => "ESC-CMD",
        }
    }
}

/// Classic Hayes S-Register bank synced directly to [`ModemEngine`] behavior.
#[derive(Clone, Debug)]
pub struct SRegisters {
    /// `S0`: Rings to auto-answer (`0` = manual `ATA`, `1..255` = auto-answer).
    pub s0_auto_answer: u8,
    /// `S2`: Online escape character ASCII code (`43` = `'+'`).
    pub s2_escape_char: u8,
    /// `S7`: Wait time for carrier after dialing (seconds, `3..=90`).
    pub s7_carrier_wait_secs: u8,
    /// `S10`: Carrier loss disconnect delay (tenths of a second, default `14`).
    pub s10_carrier_loss_ds: u8,
    /// `S11`: DTMF tone duration in milliseconds (`40..=200`, default `68`).
    pub s11_dtmf_ms: u8,
    /// `S12`: Escape guard time in 1/50th seconds (default `50` = 1.0 s).
    pub s12_guard_50ths: u8,
}

impl Default for SRegisters {
    fn default() -> Self {
        Self {
            s0_auto_answer: 1,
            s2_escape_char: b'+',
            s7_carrier_wait_secs: 15,
            s10_carrier_loss_ds: 14,
            s11_dtmf_ms: 68,
            s12_guard_50ths: 50,
        }
    }
}

/// Stateful Hayes AT command interpreter & scrollable terminal buffer.
pub struct AtProcessor {
    pub mode: AtMode,
    pub echo: bool,
    pub verbose: bool,
    pub quiet: bool,
    pub speaker_mode: u8, // M0=off, M1=on during connect, M2=always on
    pub speaker_vol: u8,  // L0..L3
    pub last_dialed: String,
    pub s_regs: SRegisters,
    pub lines: VecDeque<AtTerminalLine>,
    pub history: Vec<String>,
    last_observed_link: LinkState,
}

impl AtProcessor {
    pub fn new(initial_dial_number: &str, monitor_enabled: bool, monitor_volume: f32) -> Self {
        let speaker_vol = if monitor_volume <= 0.08 {
            0
        } else if monitor_volume <= 0.22 {
            1
        } else if monitor_volume <= 0.45 {
            2
        } else {
            3
        };
        let mut p = Self {
            mode: AtMode::Command,
            echo: true,
            verbose: true,
            quiet: false,
            speaker_mode: if monitor_enabled { 2 } else { 0 },
            speaker_vol,
            last_dialed: if initial_dial_number.trim().is_empty() {
                DIAL_NUMBER.to_string()
            } else {
                initial_dial_number.trim().to_string()
            },
            s_regs: SRegisters::default(),
            lines: VecDeque::with_capacity(MAX_TERMINAL_LINES),
            history: Vec::with_capacity(MAX_CMD_HISTORY),
            last_observed_link: LinkState::Idle,
        };
        p.push_line(
            AtLineKind::Banner,
            "MODEM-TUN HAYES/V.250 AT TERMINAL  [V.42 LAPM + V.42bis]",
        );
        p.push_line(
            AtLineKind::Info,
            "Type ATDT 1145141919 to dial, ATI6 for link stats, AT&V for profile, AT? for help.",
        );
        p
    }

    pub fn push_line(&mut self, kind: AtLineKind, text: impl Into<String>) {
        if self.lines.len() >= MAX_TERMINAL_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(AtTerminalLine {
            kind,
            text: text.into(),
        });
    }

    pub fn clear(&mut self) {
        self.lines.clear();
    }

    fn emit_ok(&mut self) {
        if !self.quiet {
            let txt = if self.verbose { "OK" } else { "0" };
            self.push_line(AtLineKind::Ok, txt);
        }
    }

    fn emit_error(&mut self) {
        if !self.quiet {
            let txt = if self.verbose { "ERROR" } else { "4" };
            self.push_line(AtLineKind::Error, txt);
        }
    }

    fn emit_no_carrier(&mut self) {
        if !self.quiet {
            let txt = if self.verbose { "NO CARRIER" } else { "3" };
            self.push_line(AtLineKind::Error, txt);
        }
    }

    fn format_connect_banner(engine: &ModemEngine, snap: &TelemetrySnapshot) -> String {
        let (bps, mod_name) = if engine.config.preset == ModemPreset::Vx2HyperOfdm {
            if let Some(p) = snap.negotiated_vx2_profile {
                (p.net_bitrate_bps(), p.label())
            } else {
                (engine.config.preset.bitrate_bps(), "VX2-OFDM".to_string())
            }
        } else if engine.config.preset == ModemPreset::Vx1HyperBand {
            if let Some(t) = snap.negotiated_vx1_tier {
                (t.bitrate_bps(), t.code().to_string())
            } else {
                (engine.config.preset.bitrate_bps(), "VX1".to_string())
            }
        } else {
            (
                engine.config.preset.bitrate_bps(),
                preset_short_code(engine.config.preset).to_string(),
            )
        };

        let ec = if engine.config.v42_enabled {
            " / V42-LAPM"
        } else {
            " / NONE"
        };
        let dc = if engine.config.v42_enabled && engine.config.v42bis_enabled {
            " / V42bis"
        } else {
            ""
        };
        format!("CONNECT {} / {}{}{}", bps, mod_name, ec, dc)
    }

    /// Observe asynchronous link state transitions from the background DSP threads and emit
    /// authentic unsolicited Hayes result codes (`RING`, `CONNECT ...`, `NO CARRIER`).
    pub fn sync_link_state(&mut self, engine: &ModemEngine, snap: &TelemetrySnapshot) {
        let cur = snap.link_state;
        if cur == self.last_observed_link {
            return;
        }
        let prev = self.last_observed_link;
        self.last_observed_link = cur;

        // If speaker mode is M1 (speaker ON only during handshake), mute automatically once online!
        if self.speaker_mode == 1 {
            let want_mon = matches!(cur, LinkState::Handshaking | LinkState::WaitingForCall);
            engine.audio_params.set_monitor_enabled(want_mon);
        }

        match cur {
            LinkState::WaitingForCall => {
                if !self.quiet && prev == LinkState::Idle {
                    self.push_line(AtLineKind::Info, "WAITING FOR RING...");
                }
            }
            LinkState::Handshaking => {
                if prev == LinkState::WaitingForCall && !self.quiet {
                    self.push_line(
                        AtLineKind::Info,
                        if self.verbose { "RING" } else { "2" },
                    );
                }
            }
            LinkState::Online => {
                self.mode = AtMode::OnlineData;
                if !self.quiet {
                    let banner = if self.verbose {
                        Self::format_connect_banner(engine, snap)
                    } else {
                        "1".to_string()
                    };
                    self.push_line(AtLineKind::ResultConnect, banner);
                }
            }
            LinkState::NoCarrier => {
                self.mode = AtMode::Command;
                self.emit_no_carrier();
            }
            LinkState::Idle => {
                if prev == LinkState::Online {
                    self.emit_no_carrier();
                }
                self.mode = AtMode::Command;
            }
        }
    }

    /// Execute one line typed by the user into the AT Terminal.
    pub fn execute_line(&mut self, raw: &str, engine: &mut ModemEngine) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }

        // Save in command history (avoiding consecutive duplicate entries).
        if self.history.last().map(|s| s.as_str()) != Some(trimmed) {
            if self.history.len() >= MAX_CMD_HISTORY {
                self.history.remove(0);
            }
            self.history.push(trimmed.to_string());
        }

        if self.echo {
            self.push_line(AtLineKind::Command, format!("> {}", trimmed));
        }

        // Authentic `+++` (or 3x S2 escape char) switches Online Data Mode -> Online Command Mode!
        let esc_seq: String = std::iter::repeat_n(self.s_regs.s2_escape_char as char, 3).collect();
        if trimmed == esc_seq {
            if self.mode == AtMode::OnlineData {
                self.mode = AtMode::OnlineCommand;
                self.push_line(AtLineKind::Info, "[Escaped to Online Command Mode — carrier held]");
                self.emit_ok();
            } else {
                self.emit_ok();
            }
            return;
        }

        // In Online Data Mode, transmit typed text as a live modem test frame (or hint `+++`)!
        if self.mode == AtMode::OnlineData {
            if trimmed.eq_ignore_ascii_case("HELP") || trimmed.eq_ignore_ascii_case("AT?") {
                self.push_line(
                    AtLineKind::Info,
                    "Link is ONLINE. Type +++ to escape to AT Command Mode (without hanging up).",
                );
            } else {
                engine.send_custom_test_frame(false, trimmed);
                self.push_line(
                    AtLineKind::Info,
                    format!("[TX DATA FRAME: \"{}\"] (type +++ for AT commands)", trimmed),
                );
            }
            return;
        }

        let upper = trimmed.to_ascii_uppercase();
        if upper == "HELP" || upper == "?" || upper == "AT?" {
            self.print_help();
            self.emit_ok();
            return;
        }
        if upper == "A/" {
            if let Some(prev) = self
                .history
                .iter()
                .rev()
                .skip(1)
                .find(|h| !h.eq_ignore_ascii_case("A/"))
                .cloned()
            {
                self.execute_line(&prev, engine);
            } else {
                self.emit_error();
            }
            return;
        }

        if !upper.starts_with("AT") {
            self.emit_error();
            return;
        }

        let body = trimmed[2..].trim();
        if body.is_empty() {
            self.emit_ok();
            return;
        }

        // Handle dial commands first (`ATDT...`, `ATDP...`, `ATDL`, `ATD...`) — remainder is dial string!
        let body_upper = body.to_ascii_uppercase();
        if body_upper.starts_with('D') {
            self.handle_dial_command(&body[1..], engine);
            return;
        }

        // Handle extended `+` commands cleanly (`AT+MS=...`, `AT+DUP=...`, `AT+HS=...`, etc.).
        if body_upper.starts_with('+') {
            self.handle_plus_command(body, engine);
            return;
        }

        // Parse standard Hayes command chain (supports spaces or chained tokens like `ATZ E1 V1 M1 L2 &Q5 %C1`).
        self.handle_standard_chain(body, engine);
    }

    fn handle_dial_command(&mut self, rest: &str, engine: &mut ModemEngine) {
        let trimmed = rest.trim();
        let upper = trimmed.to_ascii_uppercase();
        let dial_str = if upper == "L" {
            self.last_dialed.clone()
        } else {
            let digits = trimmed
                .strip_prefix(['T', 't', 'P', 'p'])
                .unwrap_or(trimmed)
                .trim();
            if digits.is_empty() {
                self.last_dialed.clone()
            } else {
                digits
                    .chars()
                    .filter(|c| c.is_ascii_digit() || *c == '*' || *c == '#')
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
        engine.config.dtmf_duration_ms = self.s_regs.s11_dtmf_ms as u32;
        engine.config.carrier_wait_secs = self.s_regs.s7_carrier_wait_secs as u32;

        if self.speaker_mode >= 1 {
            engine.config.monitor_enabled = true;
            engine.audio_params.set_monitor_enabled(true);
        }

        self.push_line(
            AtLineKind::Info,
            format!(
                "DIALING {} ({} | {})...",
                effective,
                engine.config.preset.label(),
                engine.config.duplex.label()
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

    fn handle_plus_command(&mut self, body: &str, engine: &mut ModemEngine) {
        let upper = body.trim().to_ascii_uppercase();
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
                    "+MS: (BELL103,V21,BELL202,V22,V22BIS,V32-4800,V29,V32,VX1,VX2)",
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

    fn handle_standard_chain(&mut self, body: &str, engine: &mut ModemEngine) {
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
                // Extended `&` commands: &F (factory reset), &V (view profile), &Q (V.42 mode)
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
                // Extended `\` commands (Microcom/Hayes V.42 error control alias: \N0=direct, \N3=V.42)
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
                            2 | 3 | 4 => {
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
                            Self::format_connect_banner(engine, &snap)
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
        engine.hang_up();
        self.mode = AtMode::Command;
        self.last_observed_link = LinkState::Idle;
        self.echo = true;
        self.verbose = true;
        self.quiet = false;
        self.s_regs = SRegisters::default();
        engine.config.dtmf_duration_ms = self.s_regs.s11_dtmf_ms as u32;
        engine.config.carrier_wait_secs = self.s_regs.s7_carrier_wait_secs as u32;
        engine.config.v42_enabled = true;
        engine.config.v42bis_enabled = true;
        engine.config.dial_number = DIAL_NUMBER.to_string();
        self.last_dialed = DIAL_NUMBER.to_string();
        self.push_line(AtLineKind::Info, "MODEM RESET TO FACTORY PROFILE (&F)");
    }

    fn read_s_reg(&self, reg: u32, engine: &ModemEngine) -> Option<u8> {
        match reg {
            0 => Some(self.s_regs.s0_auto_answer),
            2 => Some(self.s_regs.s2_escape_char),
            7 => Some(self.s_regs.s7_carrier_wait_secs),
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
            10 => self.s_regs.s10_carrier_loss_ds = v.max(1),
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

    fn handle_inquiry(&mut self, code: u32, engine: &ModemEngine) {
        let snap = engine.telemetry.snapshot();
        match code {
            0 => {
                self.push_line(AtLineKind::Info, "MODEM-TUN 170K HYPERBAND / V.250 DCE");
            }
            1 => {
                self.push_line(
                    AtLineKind::Info,
                    "DSP: 48kHz | Bell103/V21/Bell202/V22/V22bis/V29/V32/V.X1(FSE+DFE)/V.X2(OFDM+LDPC)",
                );
            }
            3 => {
                self.push_line(
                    AtLineKind::Info,
                    "MODEM-TUN v0.1.0 — ciisaichan & Gemini Neon",
                );
            }
            4 | 5 => {
                self.print_active_profile(engine);
            }
            6 | 7 => {
                // Classic USRobotics Courier ATI6 Live Link Diagnostics!
                let a = &snap.node_a;
                let ec_str = if engine.config.v42_enabled {
                    "V.42 LAPM (ARQ)"
                } else {
                    "NONE (Direct)"
                };
                let dc_str = if engine.config.v42_enabled && engine.config.v42bis_enabled {
                    format!("V.42bis LZ77 ({:.2}x)", a.compression_ratio())
                } else {
                    "NONE".to_string()
                };
                let snr_str = a
                    .measured_snr_db
                    .map(|s| format!("{:.1} dB", s))
                    .unwrap_or_else(|| "N/A".to_string());
                let fmax_str = a
                    .measured_fmax_hz
                    .map(|f| format!("{:.1} kHz", f / 1000.0))
                    .unwrap_or_else(|| "N/A".to_string());

                self.push_line(AtLineKind::Banner, "MODEM-TUN LINK DIAGNOSTICS (ATI6)");
                self.push_line(
                    AtLineKind::Info,
                    format!(
                        "State      : {}   Backend: {}",
                        snap.link_state.label(),
                        snap.active_backend
                    ),
                );
                self.push_line(
                    AtLineKind::Info,
                    format!(
                        "Modulation : {}   Duplex: {}",
                        engine.config.preset.label(),
                        engine.config.duplex.label()
                    ),
                );
                self.push_line(
                    AtLineKind::Info,
                    format!("Protocol   : {}   Compression: {}", ec_str, dc_str),
                );
                self.push_line(
                    AtLineKind::Info,
                    format!(
                        "Line Probe : SNR={}   fmax={}   RX EVM={:.1}%",
                        snr_str, fmax_str, a.evm_rms_percent
                    ),
                );
                if engine.config.duplex == DuplexMode::AecFullDuplexMono
                    || a.aec_erle_db > 0.1
                    || a.aec_delay_ms > 0.1
                {
                    let b_part = snap
                        .node_b
                        .as_ref()
                        .map(|b| format!("  |  B: ERLE={:.1}dB D={:.1}ms", b.aec_erle_db, b.aec_delay_ms))
                        .unwrap_or_default();
                    self.push_line(
                        AtLineKind::Info,
                        format!(
                            "AEC Echo   : A: ERLE={:.1}dB D={:.1}ms{}",
                            a.aec_erle_db, a.aec_delay_ms, b_part
                        ),
                    );
                }
                self.push_line(
                    AtLineKind::Info,
                    format!(
                        "Node A     : TX={} ({}B)  RX={} ({}B)  Retx={}  SRA={}  CRC-Err={}",
                        a.tx_packets,
                        a.tx_bytes,
                        a.rx_packets,
                        a.rx_bytes,
                        a.v42_retransmits,
                        a.sra_switches,
                        a.crc_errors
                    ),
                );
                if let Some(ref b) = snap.node_b {
                    self.push_line(
                        AtLineKind::Info,
                        format!(
                            "Node B     : TX={} ({}B)  RX={} ({}B)  Retx={}  SRA={}  CRC-Err={}  DC={:.2}x",
                            b.tx_packets,
                            b.tx_bytes,
                            b.rx_packets,
                            b.rx_bytes,
                            b.v42_retransmits,
                            b.sra_switches,
                            b.crc_errors,
                            b.compression_ratio()
                        ),
                    );
                }
            }
            _ => {
                self.push_line(AtLineKind::Info, "MODEM-TUN V.250 DCE (try ATI0, ATI1, ATI3, ATI6)");
            }
        }
    }

    fn print_active_profile(&mut self, engine: &ModemEngine) {
        self.push_line(AtLineKind::Banner, "ACTIVE PROFILE (AT&V):");
        self.push_line(
            AtLineKind::Info,
            format!(
                "E{} Q{} V{} M{} L{} &Q{} %C{} SRA={} DIAL={} MS={} DUP={}",
                u8::from(self.echo),
                u8::from(self.quiet),
                u8::from(self.verbose),
                self.speaker_mode,
                self.speaker_vol,
                if engine.config.v42_enabled { 5 } else { 0 },
                if engine.config.v42bis_enabled { 1 } else { 0 },
                u8::from(engine.config.sra_enabled),
                engine.config.dial_number,
                preset_short_code(engine.config.preset),
                match engine.config.duplex {
                    DuplexMode::StereoSplit => "STEREO",
                    DuplexMode::FddMono => "FDD",
                    DuplexMode::HalfDuplexMono => "HALF",
                    DuplexMode::AecFullDuplexMono => "AEC",
                }
            ),
        );
        self.push_line(
            AtLineKind::Info,
            format!(
                "S00:{:03}  S02:{:03}  S07:{:03}  S10:{:03}  S11:{:03}  S12:{:03}  S37:{:03}",
                self.s_regs.s0_auto_answer,
                self.s_regs.s2_escape_char,
                self.s_regs.s7_carrier_wait_secs,
                self.s_regs.s10_carrier_loss_ds,
                self.s_regs.s11_dtmf_ms,
                self.s_regs.s12_guard_50ths,
                self.read_s_reg(37, engine).unwrap_or(0),
            ),
        );
    }

    fn print_help(&mut self) {
        self.push_line(AtLineKind::Banner, "SUPPORTED HAYES / V.250 AT COMMANDS:");
        self.push_line(
            AtLineKind::Info,
            "  ATDT <num> / ATDL / ATA / ATH   Dial DTMF / Redial / Answer / Hang up",
        );
        self.push_line(
            AtLineKind::Info,
            "  +++ / ATO                       Escape to command mode / Return online",
        );
        self.push_line(
            AtLineKind::Info,
            "  ATZ / AT&F / AT&V / ATI6        Reset / Factory / Profile / Link stats",
        );
        self.push_line(
            AtLineKind::Info,
            "  AT&Q5 / AT&Q0  |  AT%C1 / AT%C0 Toggle V.42 LAPM ARQ | V.42bis LZ77",
        );
        self.push_line(
            AtLineKind::Info,
            "  AT+MS=<mod>  (BELL103,V21,BELL202,V22,V22BIS,V29,V32-4800,V32,VX1,VX2)",
        );
        self.push_line(
            AtLineKind::Info,
            "  AT+DUP=<STEREO|FDD|HALF|AEC> | AT+AEC? | AT+HS=<AUTO|V8|OFF> | AT+SRA=<0|1>",
        );
        self.push_line(
            AtLineKind::Info,
            "  ATM0..2 / ATL0..3 / ATE0..1 / ATV0..1 / ATS11=<ms> / ATS7=<s>",
        );
        self.push_line(
            AtLineKind::Info,
            "  AT+TEST / AT+BURST / AT+SNR=<dB> / AT+PSTN=<0|1>",
        );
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

pub fn preset_short_code(p: ModemPreset) -> &'static str {
    match p {
        ModemPreset::Bell103 => "BELL103",
        ModemPreset::V21 => "V21",
        ModemPreset::Bell202 => "BELL202",
        ModemPreset::V22 => "V22",
        ModemPreset::V22bis => "V22BIS",
        ModemPreset::V32_4800 => "V32-4800",
        ModemPreset::V29_9600 => "V29",
        ModemPreset::V32_9600 => "V32",
        ModemPreset::Vx1HyperBand => "VX1",
        ModemPreset::Vx2HyperOfdm => "VX2",
    }
}

fn parse_preset_code(s: &str) -> Option<ModemPreset> {
    match s.trim().to_ascii_uppercase().as_str() {
        "BELL103" | "B103" | "103" => Some(ModemPreset::Bell103),
        "V21" | "V.21" => Some(ModemPreset::V21),
        "BELL202" | "B202" | "202" => Some(ModemPreset::Bell202),
        "V22" | "V.22" => Some(ModemPreset::V22),
        "V22BIS" | "V.22BIS" => Some(ModemPreset::V22bis),
        "V32-4800" | "V.32-4800" | "V32_4800" => Some(ModemPreset::V32_4800),
        "V29" | "V.29" | "V29-9600" => Some(ModemPreset::V29_9600),
        "V32" | "V.32" | "V32-9600" | "V32BIS" => Some(ModemPreset::V32_9600),
        "VX1" | "V.X1" | "HYPERBAND" => Some(ModemPreset::Vx1HyperBand),
        "VX2" | "V.X2" | "HYPEROFDM" => Some(ModemPreset::Vx2HyperOfdm),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CliArgs;
    use clap::Parser;

    fn test_engine() -> ModemEngine {
        let cli = CliArgs::parse_from(["modem-tun", "--virtual-wire", "--no-tun", "--no-handshake"]);
        ModemEngine::new(crate::config::AppConfig::from_cli(cli))
    }

    #[test]
    fn hayes_at_command_chain_s_registers_and_escape_sequence() {
        let mut engine = test_engine();
        let mut at = AtProcessor::new(&engine.config.dial_number, false, 0.18);

        // Chained configuration command + V.42 / V.42bis / S-registers.
        at.execute_line("AT E1 V1 M2 L3 &Q0 %C0 S11=95 S7=25", &mut engine);
        assert!(at.echo);
        assert!(at.verbose);
        assert_eq!(at.speaker_mode, 2);
        assert_eq!(at.speaker_vol, 3);
        assert!(!engine.config.v42_enabled);
        assert!(!engine.config.v42bis_enabled);
        assert_eq!(engine.config.dtmf_duration_ms, 95);
        assert_eq!(engine.config.carrier_wait_secs, 25);
        assert_eq!(at.lines.back().unwrap().text, "OK");

        // Verify V.X2 SRA and AEC 2-Wire Full-Duplex AT commands.
        at.execute_line("AT+MS=VX2", &mut engine);
        assert_eq!(engine.config.preset, ModemPreset::Vx2HyperOfdm);
        at.execute_line("AT+SRA=1", &mut engine);
        assert!(engine.config.sra_enabled);
        at.execute_line("AT+DUP=AEC", &mut engine);
        assert_eq!(engine.config.duplex, DuplexMode::AecFullDuplexMono);
        at.execute_line("AT+AEC?", &mut engine);
        assert!(at.lines.iter().any(|l| l.text.contains("+AEC: ON")));
        at.execute_line("AT+DUP=STEREO", &mut engine);
        assert_eq!(engine.config.duplex, DuplexMode::StereoSplit);

        // Re-enable V.42 + V.42bis and switch preset via AT+MS=VX1.
        at.execute_line("AT &Q5 %C1", &mut engine);
        assert!(engine.config.v42_enabled);
        assert!(engine.config.v42bis_enabled);
        at.execute_line("AT+MS=VX1", &mut engine);
        assert_eq!(engine.config.preset, ModemPreset::Vx1HyperBand);

        // Query S11 register.
        at.execute_line("ATS11?", &mut engine);
        assert!(at.lines.iter().any(|l| l.text == "095"));

        // Dial custom number (handshake=off -> instant ONLINE + CONNECT banner).
        at.execute_line("ATDT 8675309", &mut engine);
        assert_eq!(engine.config.dial_number, "8675309");
        assert_eq!(at.mode, AtMode::OnlineData);
        assert!(
            at.lines
                .iter()
                .any(|l| l.kind == AtLineKind::ResultConnect && l.text.contains("V42-LAPM")),
            "expected CONNECT ... V42-LAPM banner, got {:?}",
            at.lines
        );

        // Escape sequence `+++` enters OnlineCommand without dropping carrier, `ATI6` works, `ATO` returns!
        at.execute_line("+++", &mut engine);
        assert_eq!(at.mode, AtMode::OnlineCommand);
        assert!(engine.is_running());

        at.execute_line("ATI6", &mut engine);
        assert!(at.lines.iter().any(|l| l.text.contains("LINK DIAGNOSTICS")));

        at.execute_line("ATO", &mut engine);
        assert_eq!(at.mode, AtMode::OnlineData);

        // Escape & hang up via ATH.
        at.execute_line("+++", &mut engine);
        at.execute_line("ATH", &mut engine);
        assert_eq!(at.mode, AtMode::Command);
        assert!(!engine.is_running());
    }
}
