//! AT inquiry (`ATI0..7`), active profile dump (`AT&V`), and command reference (`AT?`).

use crate::config::DuplexMode;
use crate::engine::ModemEngine;

use super::{preset_short_code, AtLineKind, AtProcessor};

impl AtProcessor {
    pub(super) fn handle_inquiry(&mut self, code: u32, engine: &ModemEngine) {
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

    pub(super) fn print_active_profile(&mut self, engine: &ModemEngine) {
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

    pub(super) fn print_help(&mut self) {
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
