//! Authentic Hayes / ITU-T V.250 AT Command Processor & S-Register bank for `modem-tun`.
//!
//! Operates directly against the live [`ModemEngine`], supporting classic dial-up command lines
//! (including chained commands such as `ATZ E1 V1 M1 L2 &Q5 %C1`), `ATDT <number>` DTMF dialing,
//! `+++` online escape / `ATO` return-to-online, `ATS<n>?` / `ATS<n>=<v>` S-registers,
//! USRobotics-style `ATI6` live link diagnostics, `AT&V` profile dumps, and asynchronous
//! `CONNECT` / `NO CARRIER` / `RING` result codes.


pub mod bridge;
mod commands;
mod diagnostics;

#[cfg(test)]
mod tests;

use std::collections::VecDeque;

use crate::config::ModemPreset;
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
    /// `S8`: Pause time for dial comma modifier `,` (seconds, `0..=60`, default `2`).
    pub s8_pause_secs: u8,
    /// `S10`: Carrier loss disconnect delay (tenths of a second, default `14`, `0` = disabled).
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
            s8_pause_secs: 2,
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
    /// `ATX0..X4`: Result code verbosity & blind-dial mode (default `4`).
    pub x_result_mode: u8,
    pub speaker_mode: u8, // M0=off, M1=on during connect, M2=always on
    pub speaker_vol: u8,  // L0..L3
    pub last_dialed: String,
    pub s_regs: SRegisters,
    pub lines: VecDeque<AtTerminalLine>,
    pub history: Vec<String>,
    last_observed_link: LinkState,
    capture_reply: Option<Vec<String>>,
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
            x_result_mode: 4,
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
            capture_reply: None,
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
        let text = text.into();
        if let Some(ref mut cap) = self.capture_reply {
            if kind != AtLineKind::Command {
                cap.push(text.clone());
            }
        }
        if self.lines.len() >= MAX_TERMINAL_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(AtTerminalLine { kind, text });
    }

    /// Execute one AT command line and return the response lines produced (excluding local `> ` echo).
    pub fn execute_line_capturing(&mut self, raw: &str, engine: &mut ModemEngine) -> Vec<String> {
        self.capture_reply = Some(Vec::new());
        self.execute_line(raw, engine);
        self.capture_reply.take().unwrap_or_default()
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

    fn effective_connect_bps(engine: &ModemEngine, snap: &TelemetrySnapshot) -> u32 {
        if engine.config.preset == ModemPreset::Vx2HyperOfdm {
            snap.negotiated_vx2_profile
                .map(|p| p.net_bitrate_bps())
                .unwrap_or_else(|| engine.config.preset.bitrate_bps())
        } else if engine.config.preset == ModemPreset::Vx1HyperBand {
            snap.negotiated_vx1_tier
                .map(|t| t.bitrate_bps())
                .unwrap_or_else(|| engine.config.preset.bitrate_bps())
        } else {
            engine.config.preset.bitrate_bps()
        }
    }

    /// Format the Hayes `CONNECT` banner honoring `ATX0..X4` result-code verbosity.
    pub fn format_connect_banner_for_mode(
        &self,
        engine: &ModemEngine,
        snap: &TelemetrySnapshot,
    ) -> String {
        match self.x_result_mode {
            0 => "CONNECT".to_string(),
            1 => format!("CONNECT {}", Self::effective_connect_bps(engine, snap)),
            _ => Self::format_connect_banner(engine, snap),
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
                        self.format_connect_banner_for_mode(engine, snap)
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
