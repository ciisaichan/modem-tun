//! Unit tests for the Hayes / V.250 AT command processor and S-register bank.

use super::*;
use crate::config::DuplexMode;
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
