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

#[test]
fn at_v250_gmi_gmm_gmr_gci_x_and_numeric_ms() {
    let mut engine = test_engine();
    let mut at = AtProcessor::new(&engine.config.dial_number, false, 0.18);

    // ITU-T V.250 identification strings.
    let gmi = at.execute_line_capturing("AT+GMI", &mut engine);
    assert_eq!(gmi, vec!["ciisaichan & Gemini Neon", "OK"]);

    let gmm = at.execute_line_capturing("AT+GMM", &mut engine);
    assert_eq!(gmm, vec!["MODEM-TUN IP-over-Audio", "OK"]);

    let gmr = at.execute_line_capturing("AT+GMR", &mut engine);
    assert_eq!(gmr, vec![format!("v{}", env!("CARGO_PKG_VERSION")), "OK".to_string()]);

    // ITU-T T.35 Country/Region tones (`AT+GCI`).
    let gci_list = at.execute_line_capturing("AT+GCI=?", &mut engine);
    assert!(gci_list[0].contains("B5") && gci_list[0].contains("26") && gci_list[0].contains("FD"));
    assert_eq!(gci_list.last().map(String::as_str), Some("OK"));

    let gci_set_cn = at.execute_line_capturing("AT+GCI=26", &mut engine);
    assert_eq!(engine.config.region, crate::config::RegionCode::China);
    assert!(gci_set_cn[0].contains("26"));
    assert_eq!(gci_set_cn.last().map(String::as_str), Some("OK"));

    let gci_query = at.execute_line_capturing("AT+GCI?", &mut engine);
    assert!(gci_query[0].contains("26") && gci_query[0].contains("China"));

    let gci_set_jp = at.execute_line_capturing("AT+GCI=JAPAN", &mut engine);
    assert_eq!(engine.config.region, crate::config::RegionCode::Japan);
    assert_eq!(gci_set_jp.last().map(String::as_str), Some("OK"));

    let gci_bad = at.execute_line_capturing("AT+GCI=ZZ", &mut engine);
    assert_eq!(gci_bad, vec!["ERROR"]);

    // Numeric ITU-T `AT+MS` modulation codes.
    let cases = [
        ("103", ModemPreset::Bell103),
        ("21", ModemPreset::V21),
        ("202", ModemPreset::Bell202),
        ("22", ModemPreset::V22),
        ("122", ModemPreset::V22bis),
        ("29", ModemPreset::V29_9600),
        ("32", ModemPreset::V32_9600),
    ];
    for (code, expected) in cases {
        let resp = at.execute_line_capturing(&format!("AT+MS={}", code), &mut engine);
        assert_eq!(resp.last().map(String::as_str), Some("OK"));
        assert_eq!(engine.config.preset, expected, "AT+MS={}", code);
    }

    // `\N0..N5` error control alias.
    assert_eq!(
        at.execute_line_capturing("AT\\N0", &mut engine).last().map(String::as_str),
        Some("OK")
    );
    assert!(!engine.config.v42_enabled);
    for n in [3, 4, 5] {
        assert_eq!(
            at.execute_line_capturing(&format!("AT\\N{}", n), &mut engine)
                .last()
                .map(String::as_str),
            Some("OK")
        );
        assert!(engine.config.v42_enabled, "AT\\N{} should enable V.42", n);
    }
    assert_eq!(at.execute_line_capturing("AT\\N9", &mut engine), vec!["ERROR"]);

    // S8 comma pause & S10 carrier-loss sync.
    assert_eq!(at.execute_line_capturing("ATS8=5 S10=25", &mut engine), vec!["OK"]);
    assert_eq!(engine.config.s8_pause_secs, 5);
    assert_eq!(engine.config.carrier_loss_ds, 25);
    assert_eq!(at.execute_line_capturing("ATS8?", &mut engine), vec!["005", "OK"]);
    assert_eq!(at.execute_line_capturing("ATS10?", &mut engine), vec!["025", "OK"]);
    assert_eq!(at.execute_line_capturing("ATS10=0", &mut engine), vec!["OK"]);
    assert_eq!(engine.config.carrier_loss_ds, 0);

    // `ATX0` suppresses bitrate/protocol in `CONNECT` banner, `ATX4` restores full banner.
    assert_eq!(at.execute_line_capturing("ATX0", &mut engine), vec!["OK"]);
    assert_eq!(at.x_result_mode, 0);
    let dial_x0 = at.execute_line_capturing("ATDT 5550100", &mut engine);
    assert!(
        dial_x0.iter().any(|l| l == "CONNECT"),
        "expected bare CONNECT under ATX0, got {:?}",
        dial_x0
    );
    at.execute_line("+++", &mut engine);
    at.execute_line("ATH", &mut engine);

    assert_eq!(at.execute_line_capturing("ATX4", &mut engine), vec!["OK"]);
    assert_eq!(at.execute_line_capturing("ATX9", &mut engine), vec!["ERROR"]);

    // XRUN telemetry propagation into ATI6 and AT&V.
    engine.audio_params.inc_tx_underruns();
    engine.audio_params.inc_tx_underruns();
    engine.audio_params.inc_rx_overruns();
    engine.telemetry.set_audio_xruns(
        engine.audio_params.get_tx_underruns(),
        engine.audio_params.get_rx_overruns(),
    );
    let ati6 = at.execute_line_capturing("ATI6", &mut engine).join("\n");
    assert!(ati6.contains("+GCI=00"), "ATI6 missing +GCI: {}", ati6);
    assert!(ati6.contains("S8=5s"), "ATI6 missing S8: {}", ati6);
    assert!(ati6.contains("S10=0ds"), "ATI6 missing S10: {}", ati6);
    assert!(ati6.contains("X=4"), "ATI6 missing ATX: {}", ati6);
    assert!(
        ati6.contains("Audio XRUNs (TX/RX): 2/1"),
        "ATI6 missing XRUNs: {}",
        ati6
    );

    let atv = at.execute_line_capturing("AT&V", &mut engine).join("\n");
    assert!(atv.contains("X4") && atv.contains("+GCI=00") && atv.contains("S08:005"));
    assert!(atv.contains("Audio XRUNs (TX/RX): 2/1"), "AT&V missing XRUNs: {}", atv);
}

#[test]
fn at_dial_modifiers_comma_pulse_and_profile_save_reset() {
    let mut engine = test_engine();
    let mut at = AtProcessor::new(&engine.config.dial_number, false, 0.18);

    // ATDT preserves comma `,` pause and extended A/B/C/D DTMF tones.
    at.execute_line("ATDT 9,555*#abcd", &mut engine);
    assert_eq!(engine.config.dial_number, "9,555*#ABCD");
    assert!(!engine.config.pulse_dial);
    at.execute_line("+++", &mut engine);
    at.execute_line("ATH", &mut engine);

    // ATDP switches to rotary pulse dialing and preserves `,` pause.
    at.execute_line("ATDP 9,1234", &mut engine);
    assert_eq!(engine.config.dial_number, "9,1234");
    assert!(engine.config.pulse_dial);
    at.execute_line("+++", &mut engine);
    at.execute_line("ATH", &mut engine);

    // AT&W saves profile to isolated temporary config dir, and AT&F restores factory defaults!
    let tmp_cfg = std::env::temp_dir().join(format!(
        "modem_tun_atw_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = std::fs::create_dir_all(&tmp_cfg);

    #[cfg(windows)]
    const ENV_KEY: &str = "APPDATA";
    #[cfg(not(windows))]
    const ENV_KEY: &str = "XDG_CONFIG_HOME";

    let prev_env = std::env::var_os(ENV_KEY);
    std::env::set_var(ENV_KEY, &tmp_cfg);

    at.execute_line("AT+GCI=FD", &mut engine);
    at.execute_line("ATS8=4 S10=30", &mut engine);
    let save_resp = at.execute_line_capturing("AT&W", &mut engine);

    // Restore env var immediately after AT&W.
    if let Some(prev) = prev_env {
        std::env::set_var(ENV_KEY, prev);
    } else {
        std::env::remove_var(ENV_KEY);
    }

    assert!(
        save_resp.iter().any(|l| l.contains("PROFILE SAVED:")),
        "expected PROFILE SAVED response, got {:?}",
        save_resp
    );
    assert_eq!(save_resp.last().map(String::as_str), Some("OK"));
    let saved_file = tmp_cfg.join("modem-tun").join("profile.ini");
    assert!(saved_file.exists(), "profile.ini should be written by AT&W");
    let saved_txt = std::fs::read_to_string(&saved_file).unwrap();
    assert!(saved_txt.contains("region = europe") || saved_txt.contains("region = FD"));
    let _ = std::fs::remove_dir_all(&tmp_cfg);

    // AT&F factory reset delegates to engine.reset_factory_defaults().
    let reset_resp = at.execute_line_capturing("AT&F", &mut engine);
    assert_eq!(reset_resp.last().map(String::as_str), Some("OK"));
    assert_eq!(engine.config.region, crate::config::RegionCode::Usa);
    assert!(!engine.config.pulse_dial);
    assert_eq!(engine.config.s8_pause_secs, 2);
    assert_eq!(engine.config.carrier_loss_ds, 14);
    assert_eq!(engine.config.preset, ModemPreset::V29_9600);
    assert_eq!(at.s_regs.s8_pause_secs, 2);
    assert_eq!(at.s_regs.s10_carrier_loss_ds, 14);
}
