//! Zero-dependency persistent user profile store (`AT&W` / `AT&F`) using a simple `key = value`
//! INI file in the platform's standard user configuration directory.

use std::fs;
use std::path::{Path, PathBuf};

use clap::ValueEnum;

use super::{
    AppConfig, CliArgs, DuplexMode, HandshakeStyle, ModeCommand, ModemPreset, NodeRole, RegionCode,
};

const PROFILE_DIR_NAME: &str = "modem-tun";
const PROFILE_FILE_NAME: &str = "profile.ini";
const DEFAULT_DIAL_NUMBER: &str = "1145141919";

/// Parsed contents of a persisted `profile.ini` file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SavedProfile {
    pub is_loopback: Option<bool>,
    pub node_role: Option<NodeRole>,
    pub local_ip: Option<String>,
    pub peer_ip: Option<String>,
    pub node_b_local_ip: Option<String>,
    pub node_b_peer_ip: Option<String>,
    pub preset: Option<ModemPreset>,
    pub duplex: Option<DuplexMode>,
    pub mtu: Option<u16>,
    pub dial_number: Option<String>,
    pub region: Option<RegionCode>,
    pub pulse_dial: Option<bool>,
    pub s8_pause_secs: Option<u8>,
    pub carrier_loss_ds: Option<u8>,
    pub dtmf_duration_ms: Option<u32>,
    pub carrier_wait_secs: Option<u32>,
    pub v42_enabled: Option<bool>,
    pub v42bis_enabled: Option<bool>,
    pub sra_enabled: Option<bool>,
    pub handshake_style: Option<HandshakeStyle>,
    pub filter_multicast: Option<bool>,
    pub monitor_enabled: Option<bool>,
    pub monitor_volume: Option<f32>,
    pub rx_gain: Option<f32>,
    pub rx_agc: Option<bool>,
    pub echo_blank_ms: Option<u32>,
    pub snr_db: Option<f32>,
    pub pstn_filter: Option<bool>,
    pub voip_g711: Option<bool>,
    pub room_echo_enabled: Option<bool>,
    pub room_echo_delay_ms: Option<f32>,
}

/// Resolve the default user profile path:
/// - Unix/macOS: `$XDG_CONFIG_HOME/modem-tun/profile.ini` or `$HOME/.config/modem-tun/profile.ini`
/// - Windows: `%APPDATA%\modem-tun\profile.ini` (fallback `%USERPROFILE%\.config\modem-tun\profile.ini`)
pub fn resolve_profile_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            let trimmed = appdata.trim();
            if !trimmed.is_empty() {
                return Some(
                    PathBuf::from(trimmed)
                        .join(PROFILE_DIR_NAME)
                        .join(PROFILE_FILE_NAME),
                );
            }
        }
        if let Ok(home) = std::env::var("USERPROFILE") {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                return Some(
                    PathBuf::from(trimmed)
                        .join(".config")
                        .join(PROFILE_DIR_NAME)
                        .join(PROFILE_FILE_NAME),
                );
            }
        }
        None
    }

    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            let trimmed = xdg.trim();
            if !trimmed.is_empty() {
                return Some(
                    PathBuf::from(trimmed)
                        .join(PROFILE_DIR_NAME)
                        .join(PROFILE_FILE_NAME),
                );
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                return Some(
                    PathBuf::from(trimmed)
                        .join(".config")
                        .join(PROFILE_DIR_NAME)
                        .join(PROFILE_FILE_NAME),
                );
            }
        }
        None
    }
}

/// Persist the editable modem and network fields of `cfg` to the default user profile path.
#[allow(dead_code)]
pub fn save_profile(cfg: &AppConfig) -> Result<PathBuf, String> {
    let path = resolve_profile_path()
        .ok_or_else(|| "Unable to determine user config directory for profile.ini".to_string())?;
    save_profile_to_path(cfg, &path)?;
    Ok(path)
}

fn sanitize_ini_value(raw: &str) -> String {
    raw.chars()
        .filter(|c| *c != '\r' && *c != '\n')
        .collect::<String>()
        .trim()
        .to_string()
}

fn enum_value_name<T: ValueEnum>(v: T) -> String {
    v.to_possible_value()
        .map(|pv| pv.get_name().to_string())
        .unwrap_or_default()
}

/// Persist the editable modem and network fields of `cfg` to `path`.
pub fn save_profile_to_path(cfg: &AppConfig, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "Failed to create profile directory '{}': {}",
                    parent.display(),
                    e
                )
            })?;
        }
    }

    let content = format!(
        "# modem-tun saved user profile (AT&W)\n\
[profile]\n\
is_loopback = {}\n\
node_role = {}\n\
local_ip = {}\n\
peer_ip = {}\n\
node_b_local_ip = {}\n\
node_b_peer_ip = {}\n\
preset = {}\n\
duplex = {}\n\
mtu = {}\n\
dial_number = {}\n\
region = {}\n\
pulse_dial = {}\n\
s8_pause_secs = {}\n\
carrier_loss_ds = {}\n\
dtmf_duration_ms = {}\n\
carrier_wait_secs = {}\n\
v42_enabled = {}\n\
v42bis_enabled = {}\n\
sra_enabled = {}\n\
handshake_style = {}\n\
filter_multicast = {}\n\
monitor_enabled = {}\n\
monitor_volume = {:.4}\n\
rx_gain = {:.4}\n\
rx_agc = {}\n\
echo_blank_ms = {}\n\
snr_db = {:.2}\n\
pstn_filter = {}\n\
voip_g711 = {}\n\
room_echo_enabled = {}\n\
room_echo_delay_ms = {:.2}\n",
        cfg.is_loopback,
        enum_value_name(cfg.node_role),
        sanitize_ini_value(&cfg.local_ip),
        sanitize_ini_value(&cfg.peer_ip),
        sanitize_ini_value(&cfg.node_b_local_ip),
        sanitize_ini_value(&cfg.node_b_peer_ip),
        enum_value_name(cfg.preset),
        enum_value_name(cfg.duplex),
        cfg.mtu,
        sanitize_ini_value(&cfg.dial_number),
        cfg.region.cli_name(),
        cfg.pulse_dial,
        cfg.s8_pause_secs,
        cfg.carrier_loss_ds,
        cfg.dtmf_duration_ms,
        cfg.carrier_wait_secs,
        cfg.v42_enabled,
        cfg.v42bis_enabled,
        cfg.sra_enabled,
        enum_value_name(cfg.handshake_style),
        cfg.filter_multicast,
        cfg.monitor_enabled,
        cfg.monitor_volume,
        cfg.rx_gain,
        cfg.rx_agc,
        cfg.echo_blank_ms,
        cfg.snr_db,
        cfg.pstn_filter,
        cfg.voip_g711,
        cfg.room_echo_enabled,
        cfg.room_echo_delay_ms,
    );

    fs::write(path, content)
        .map_err(|e| format!("Failed to write profile '{}': {}", path.display(), e))
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Load a saved `profile.ini` from `path`. Unknown keys are ignored for forward compatibility.
pub fn load_profile_from_path(path: &Path) -> Result<SavedProfile, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read profile '{}': {}", path.display(), e))?;
    Ok(parse_profile_ini(&text))
}

fn parse_profile_ini(text: &str) -> SavedProfile {
    let mut profile = SavedProfile::default();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with(';')
            || (line.starts_with('[') && line.ends_with(']'))
        {
            continue;
        }
        let Some((raw_k, raw_v)) = line.split_once('=') else {
            continue;
        };
        let key = raw_k.trim().to_ascii_lowercase();
        let val = raw_v.trim();
        match key.as_str() {
            "is_loopback" => profile.is_loopback = parse_bool(val),
            "node_role" => profile.node_role = NodeRole::from_str(val, true).ok(),
            "local_ip" if !val.is_empty() => profile.local_ip = Some(val.to_string()),
            "peer_ip" if !val.is_empty() => profile.peer_ip = Some(val.to_string()),
            "node_b_local_ip" if !val.is_empty() => profile.node_b_local_ip = Some(val.to_string()),
            "node_b_peer_ip" if !val.is_empty() => profile.node_b_peer_ip = Some(val.to_string()),
            "preset" => profile.preset = ModemPreset::from_str(val, true).ok(),
            "duplex" => profile.duplex = DuplexMode::from_str(val, true).ok(),
            "mtu" => profile.mtu = val.parse::<u16>().ok(),
            "dial_number" if !val.is_empty() => profile.dial_number = Some(val.to_string()),
            "region" => profile.region = RegionCode::from_str_or_hex(val),
            "pulse_dial" => profile.pulse_dial = parse_bool(val),
            "s8_pause_secs" => profile.s8_pause_secs = val.parse::<u8>().ok(),
            "carrier_loss_ds" => profile.carrier_loss_ds = val.parse::<u8>().ok(),
            "dtmf_duration_ms" => profile.dtmf_duration_ms = val.parse::<u32>().ok(),
            "carrier_wait_secs" => profile.carrier_wait_secs = val.parse::<u32>().ok(),
            "v42_enabled" => profile.v42_enabled = parse_bool(val),
            "v42bis_enabled" => profile.v42bis_enabled = parse_bool(val),
            "sra_enabled" => profile.sra_enabled = parse_bool(val),
            "handshake_style" => {
                profile.handshake_style = HandshakeStyle::from_str(val, true).ok()
            }
            "filter_multicast" => profile.filter_multicast = parse_bool(val),
            "monitor_enabled" => profile.monitor_enabled = parse_bool(val),
            "monitor_volume" => {
                profile.monitor_volume = val.parse::<f32>().ok().filter(|v| v.is_finite())
            }
            "rx_gain" => profile.rx_gain = val.parse::<f32>().ok().filter(|v| v.is_finite()),
            "rx_agc" => profile.rx_agc = parse_bool(val),
            "echo_blank_ms" => profile.echo_blank_ms = val.parse::<u32>().ok(),
            "snr_db" => profile.snr_db = val.parse::<f32>().ok().filter(|v| v.is_finite()),
            "pstn_filter" => profile.pstn_filter = parse_bool(val),
            "voip_g711" => profile.voip_g711 = parse_bool(val),
            "room_echo_enabled" => profile.room_echo_enabled = parse_bool(val),
            "room_echo_delay_ms" => {
                profile.room_echo_delay_ms = val.parse::<f32>().ok().filter(|v| v.is_finite())
            }
            _ => {}
        }
    }
    profile
}

fn cli_has_flag(raw_args: &[String], flag: &str) -> bool {
    for arg in raw_args {
        if arg == "--" {
            break;
        }
        if arg == flag {
            return true;
        }
        if let Some(rest) = arg.strip_prefix(flag) {
            if rest.starts_with('=') {
                return true;
            }
        }
    }
    false
}

/// Apply a parsed [`SavedProfile`] onto `cfg`, respecting any CLI flags explicitly passed in `raw_args`.
pub fn apply_profile_with_cli_overrides(
    cfg: &mut AppConfig,
    profile: &SavedProfile,
    cli: &CliArgs,
    raw_args: &[String],
) {
    let topology_matches = match (&cli.command, profile.is_loopback, profile.node_role) {
        (None, _, _) => true,
        (Some(ModeCommand::Loopback { .. }), Some(true), _) => true,
        (Some(ModeCommand::Node { role, .. }), Some(false), Some(saved_role)) => {
            *role == saved_role
        }
        (Some(ModeCommand::Node { .. }), Some(false), None) => true,
        _ => false,
    };

    if cli.command.is_none() {
        if let Some(v) = profile.is_loopback {
            cfg.is_loopback = v;
        }
        if let Some(role) = profile.node_role {
            cfg.node_role = role;
        }
    }

    if topology_matches {
        if !cli_has_flag(raw_args, "--local-ip") {
            if let Some(ref ip) = profile.local_ip {
                cfg.local_ip = ip.clone();
            }
        }
        if !cli_has_flag(raw_args, "--peer-ip") {
            if let Some(ref ip) = profile.peer_ip {
                cfg.peer_ip = ip.clone();
            }
        }
        if !cli_has_flag(raw_args, "--node-b-local-ip") {
            if let Some(ref ip) = profile.node_b_local_ip {
                cfg.node_b_local_ip = ip.clone();
            }
        }
        if !cli_has_flag(raw_args, "--node-b-peer-ip") {
            if let Some(ref ip) = profile.node_b_peer_ip {
                cfg.node_b_peer_ip = ip.clone();
            }
        }
    }

    if !cli_has_flag(raw_args, "--preset") {
        if let Some(preset) = profile.preset {
            cfg.preset = preset;
        }
    }
    if !cli_has_flag(raw_args, "--duplex") {
        if let Some(duplex) = profile.duplex {
            cfg.duplex = duplex;
        }
    }
    cfg.duplex = cfg.duplex.normalize_for_preset(cfg.preset);

    if !cli_has_flag(raw_args, "--mtu") {
        if let Some(mtu) = profile.mtu {
            cfg.mtu = mtu.clamp(256, 1500);
        }
    }
    if !cli_has_flag(raw_args, "--dial-number") {
        if let Some(ref num) = profile.dial_number {
            cfg.dial_number = num.clone();
        }
    }
    if !cli_has_flag(raw_args, "--region") {
        if let Some(region) = profile.region {
            cfg.region = region;
        }
    }
    if !cli_has_flag(raw_args, "--pulse-dial") {
        if let Some(pulse) = profile.pulse_dial {
            cfg.pulse_dial = pulse;
        }
    }
    if let Some(s8) = profile.s8_pause_secs {
        cfg.s8_pause_secs = s8.min(60);
    }
    if let Some(s10) = profile.carrier_loss_ds {
        cfg.carrier_loss_ds = s10;
    }
    if !cli_has_flag(raw_args, "--dtmf-ms") {
        if let Some(ms) = profile.dtmf_duration_ms {
            cfg.dtmf_duration_ms = ms.clamp(40, 200);
        }
    }
    if !cli_has_flag(raw_args, "--carrier-wait-secs") {
        if let Some(secs) = profile.carrier_wait_secs {
            cfg.carrier_wait_secs = secs.clamp(3, 90);
        }
    }
    if !cli_has_flag(raw_args, "--no-v42") {
        if let Some(v42) = profile.v42_enabled {
            cfg.v42_enabled = v42;
        }
    }
    if !cli_has_flag(raw_args, "--no-v42bis") {
        if let Some(v42bis) = profile.v42bis_enabled {
            cfg.v42bis_enabled = v42bis;
        }
    }
    if !cli_has_flag(raw_args, "--no-sra") {
        if let Some(sra) = profile.sra_enabled {
            cfg.sra_enabled = sra;
        }
    }
    if !cli_has_flag(raw_args, "--handshake-style") && !cli_has_flag(raw_args, "--no-handshake") {
        if let Some(hs) = profile.handshake_style {
            cfg.handshake_style = hs;
        }
    }
    if !cli_has_flag(raw_args, "--no-filter") {
        if let Some(flt) = profile.filter_multicast {
            cfg.filter_multicast = flt;
        }
    }
    if !cli_has_flag(raw_args, "--monitor") {
        if let Some(mon) = profile.monitor_enabled {
            cfg.monitor_enabled = mon;
        }
    }
    if !cli_has_flag(raw_args, "--monitor-volume") {
        if let Some(vol) = profile.monitor_volume {
            cfg.monitor_volume = vol.clamp(0.0, 1.0);
        }
    }
    if !cli_has_flag(raw_args, "--rx-gain") {
        if let Some(gain) = profile.rx_gain {
            cfg.rx_gain = gain.clamp(0.25, 8.0);
        }
    }
    if !cli_has_flag(raw_args, "--rx-agc") && !cli_has_flag(raw_args, "--no-rx-agc") {
        if let Some(agc) = profile.rx_agc {
            cfg.rx_agc = agc;
        }
    }
    if !cli_has_flag(raw_args, "--echo-blank-ms") {
        if let Some(ms) = profile.echo_blank_ms {
            cfg.echo_blank_ms = ms.clamp(50, 600);
        }
    }
    if !cli_has_flag(raw_args, "--snr-db") {
        if let Some(snr) = profile.snr_db {
            cfg.snr_db = snr.clamp(0.0, 60.0);
        }
    }
    if !cli_has_flag(raw_args, "--pstn-filter") {
        if let Some(pstn) = profile.pstn_filter {
            cfg.pstn_filter = pstn;
        }
    }
    if !cli_has_flag(raw_args, "--voip-g711") {
        if let Some(voip) = profile.voip_g711 {
            cfg.voip_g711 = voip;
        }
    }
    if !cli_has_flag(raw_args, "--room-echo") {
        if let Some(echo) = profile.room_echo_enabled {
            cfg.room_echo_enabled = echo;
        }
    }
    if !cli_has_flag(raw_args, "--room-echo-delay-ms") {
        if let Some(delay) = profile.room_echo_delay_ms {
            cfg.room_echo_delay_ms = delay.clamp(0.0, 80.0);
        }
    }
}

/// Load the default saved profile (when `cfg.load_profile` is true and the file exists) and merge
/// all fields that were not explicitly overridden on the command line.
#[allow(dead_code)]
pub fn apply_saved_profile_with_cli_overrides(
    cfg: &mut AppConfig,
    cli: &CliArgs,
    raw_args: &[String],
) -> Option<PathBuf> {
    if !cfg.load_profile {
        return None;
    }
    let path = resolve_profile_path()?;
    if !path.exists() {
        return None;
    }
    let profile = load_profile_from_path(&path).ok()?;
    apply_profile_with_cli_overrides(cfg, &profile, cli, raw_args);
    Some(path)
}

/// Reset editable modem, dialing, channel, and network fields of `cfg` to factory defaults (`AT&F`),
/// preserving runtime CLI transport, bridge, recording, and headless/UI flags.
pub fn reset_factory_config(cfg: &mut AppConfig) {
    cfg.is_loopback = true;
    cfg.node_role = NodeRole::Caller;
    cfg.local_ip = "10.66.0.1".to_string();
    cfg.peer_ip = "10.66.0.2".to_string();
    cfg.node_b_local_ip = "10.66.1.1".to_string();
    cfg.node_b_peer_ip = "10.66.1.2".to_string();
    cfg.preset = ModemPreset::V29_9600;
    cfg.duplex = DuplexMode::StereoSplit;
    cfg.mtu = 576;
    cfg.dial_number = DEFAULT_DIAL_NUMBER.to_string();
    cfg.region = RegionCode::Usa;
    cfg.pulse_dial = false;
    cfg.s8_pause_secs = 2;
    cfg.carrier_loss_ds = 14;
    cfg.dtmf_duration_ms = 68;
    cfg.carrier_wait_secs = 15;
    cfg.v42_enabled = true;
    cfg.v42bis_enabled = true;
    cfg.sra_enabled = true;
    cfg.handshake_style = HandshakeStyle::Auto;
    cfg.filter_multicast = true;
    cfg.monitor_enabled = false;
    cfg.monitor_volume = 0.18;
    cfg.rx_gain = 1.0;
    cfg.rx_agc = false;
    cfg.echo_blank_ms = 260;
    cfg.snr_db = 28.0;
    cfg.pstn_filter = false;
    cfg.voip_g711 = false;
    cfg.room_echo_enabled = false;
    cfg.room_echo_delay_ms = 18.0;
}

/// Remove the default saved profile file if it exists.
#[allow(dead_code)]
pub fn delete_saved_profile() -> Result<(), String> {
    let Some(path) = resolve_profile_path() else {
        return Ok(());
    };
    if path.exists() {
        fs::remove_file(&path)
            .map_err(|e| format!("Failed to delete profile '{}': {}", path.display(), e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_profile_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "modem_tun_profile_test_{}_{}_{}.ini",
            tag,
            std::process::id(),
            nanos
        ))
    }

    #[test]
    fn profile_save_load_roundtrip_preserves_all_fields() {
        let path = unique_temp_profile_path("roundtrip");

        let mut cfg = AppConfig::from_cli(CliArgs::parse_from(["modem-tun"]));
        cfg.is_loopback = false;
        cfg.node_role = NodeRole::Answerer;
        cfg.local_ip = "10.77.0.2".to_string();
        cfg.peer_ip = "10.77.0.1".to_string();
        cfg.node_b_local_ip = "10.77.1.1".to_string();
        cfg.node_b_peer_ip = "10.77.1.2".to_string();
        cfg.preset = ModemPreset::V32_9600;
        cfg.duplex = DuplexMode::HalfDuplexMono;
        cfg.mtu = 768;
        cfg.dial_number = "9,5551234#A".to_string();
        cfg.region = RegionCode::Japan;
        cfg.pulse_dial = true;
        cfg.s8_pause_secs = 4;
        cfg.carrier_loss_ds = 25;
        cfg.dtmf_duration_ms = 110;
        cfg.carrier_wait_secs = 30;
        cfg.v42_enabled = false;
        cfg.v42bis_enabled = false;
        cfg.sra_enabled = false;
        cfg.handshake_style = HandshakeStyle::ClassicV8V34;
        cfg.filter_multicast = false;
        cfg.monitor_enabled = true;
        cfg.monitor_volume = 0.45;
        cfg.rx_gain = 2.5;
        cfg.rx_agc = true;
        cfg.echo_blank_ms = 340;
        cfg.snr_db = 19.5;
        cfg.pstn_filter = true;
        cfg.voip_g711 = true;
        cfg.room_echo_enabled = true;
        cfg.room_echo_delay_ms = 27.5;

        save_profile_to_path(&cfg, &path).expect("save profile should succeed");
        let loaded = load_profile_from_path(&path).expect("load profile should succeed");
        let _ = fs::remove_file(&path);

        assert_eq!(loaded.is_loopback, Some(false));
        assert_eq!(loaded.node_role, Some(NodeRole::Answerer));
        assert_eq!(loaded.local_ip.as_deref(), Some("10.77.0.2"));
        assert_eq!(loaded.peer_ip.as_deref(), Some("10.77.0.1"));
        assert_eq!(loaded.node_b_local_ip.as_deref(), Some("10.77.1.1"));
        assert_eq!(loaded.node_b_peer_ip.as_deref(), Some("10.77.1.2"));
        assert_eq!(loaded.preset, Some(ModemPreset::V32_9600));
        assert_eq!(loaded.duplex, Some(DuplexMode::HalfDuplexMono));
        assert_eq!(loaded.mtu, Some(768));
        assert_eq!(loaded.dial_number.as_deref(), Some("9,5551234#A"));
        assert_eq!(loaded.region, Some(RegionCode::Japan));
        assert_eq!(loaded.pulse_dial, Some(true));
        assert_eq!(loaded.s8_pause_secs, Some(4));
        assert_eq!(loaded.carrier_loss_ds, Some(25));
        assert_eq!(loaded.dtmf_duration_ms, Some(110));
        assert_eq!(loaded.carrier_wait_secs, Some(30));
        assert_eq!(loaded.v42_enabled, Some(false));
        assert_eq!(loaded.v42bis_enabled, Some(false));
        assert_eq!(loaded.sra_enabled, Some(false));
        assert_eq!(loaded.handshake_style, Some(HandshakeStyle::ClassicV8V34));
        assert_eq!(loaded.filter_multicast, Some(false));
        assert_eq!(loaded.monitor_enabled, Some(true));
        assert!((loaded.monitor_volume.unwrap() - 0.45).abs() < 1e-3);
        assert!((loaded.rx_gain.unwrap() - 2.5).abs() < 1e-3);
        assert_eq!(loaded.rx_agc, Some(true));
        assert_eq!(loaded.echo_blank_ms, Some(340));
        assert!((loaded.snr_db.unwrap() - 19.5).abs() < 1e-2);
        assert_eq!(loaded.pstn_filter, Some(true));
        assert_eq!(loaded.voip_g711, Some(true));
        assert_eq!(loaded.room_echo_enabled, Some(true));
        assert!((loaded.room_echo_delay_ms.unwrap() - 27.5).abs() < 1e-2);
    }

    #[test]
    fn cli_flags_take_precedence_over_saved_profile() {
        let path = unique_temp_profile_path("override");

        let mut saved_cfg = AppConfig::from_cli(CliArgs::parse_from(["modem-tun"]));
        saved_cfg.preset = ModemPreset::V22bis;
        saved_cfg.duplex = DuplexMode::FddMono;
        saved_cfg.region = RegionCode::Europe;
        saved_cfg.pulse_dial = true;
        saved_cfg.voip_g711 = true;
        saved_cfg.mtu = 900;
        saved_cfg.s8_pause_secs = 5;
        saved_cfg.carrier_loss_ds = 20;
        saved_cfg.dial_number = "8888".to_string();
        save_profile_to_path(&saved_cfg, &path).expect("save profile");
        let saved = load_profile_from_path(&path).expect("load profile");
        let _ = fs::remove_file(&path);

        // Zero-flag invocation inherits all saved profile values.
        let raw_empty: Vec<String> = vec!["modem-tun".into()];
        let cli_empty = CliArgs::parse_from(&raw_empty);
        let mut cfg_empty = AppConfig::from_cli(cli_empty.clone());
        apply_profile_with_cli_overrides(&mut cfg_empty, &saved, &cli_empty, &raw_empty);
        assert_eq!(cfg_empty.preset, ModemPreset::V22bis);
        assert_eq!(cfg_empty.duplex, DuplexMode::FddMono);
        assert_eq!(cfg_empty.region, RegionCode::Europe);
        assert!(cfg_empty.pulse_dial);
        assert!(cfg_empty.voip_g711);
        assert_eq!(cfg_empty.mtu, 900);
        assert_eq!(cfg_empty.s8_pause_secs, 5);
        assert_eq!(cfg_empty.carrier_loss_ds, 20);
        assert_eq!(cfg_empty.dial_number, "8888");

        // Explicit CLI flags override only the specified settings; untouched ones stay from profile.
        let raw_override: Vec<String> = vec![
            "modem-tun".into(),
            "--preset".into(),
            "v29-9600".into(),
            "--region=uk".into(),
            "--mtu".into(),
            "640".into(),
            "--no-v42".into(),
        ];
        let cli_override = CliArgs::parse_from(&raw_override);
        let mut cfg_override = AppConfig::from_cli(cli_override.clone());
        apply_profile_with_cli_overrides(&mut cfg_override, &saved, &cli_override, &raw_override);
        assert_eq!(cfg_override.preset, ModemPreset::V29_9600);
        // Saved FddMono is normalized to HalfDuplexMono for single-band V29.
        assert_eq!(cfg_override.duplex, DuplexMode::HalfDuplexMono);
        assert_eq!(cfg_override.region, RegionCode::Uk);
        assert_eq!(cfg_override.mtu, 640);
        assert!(!cfg_override.v42_enabled);
        // Non-overridden fields still came from saved profile:
        assert!(cfg_override.pulse_dial);
        assert!(cfg_override.voip_g711);
        assert_eq!(cfg_override.dial_number, "8888");
        assert_eq!(cfg_override.s8_pause_secs, 5);
    }

    #[test]
    fn reset_factory_config_preserves_runtime_transport_and_bridge_flags() {
        let cli = CliArgs::parse_from([
            "modem-tun",
            "--headless",
            "--no-tun",
            "--virtual-wire",
            "--audio-udp-bind",
            "127.0.0.1:19401",
            "--audio-udp-peer",
            "127.0.0.1:19402",
            "--udp-g711",
            "--at-tcp",
            "127.0.0.1:19423",
            "--record-wav",
            "/tmp/rec.wav",
            "--region",
            "china",
            "--pulse-dial",
            "--voip-g711",
            "--preset",
            "v22bis",
            "node",
            "--role",
            "answerer",
        ]);
        let mut cfg = AppConfig::from_cli(cli);
        cfg.s8_pause_secs = 7;
        cfg.carrier_loss_ds = 33;

        reset_factory_config(&mut cfg);

        // Editable modem/network fields reset to factory defaults.
        assert!(cfg.is_loopback);
        assert_eq!(cfg.node_role, NodeRole::Caller);
        assert_eq!(cfg.local_ip, "10.66.0.1");
        assert_eq!(cfg.peer_ip, "10.66.0.2");
        assert_eq!(cfg.preset, ModemPreset::V29_9600);
        assert_eq!(cfg.duplex, DuplexMode::StereoSplit);
        assert_eq!(cfg.region, RegionCode::Usa);
        assert!(!cfg.pulse_dial);
        assert!(!cfg.voip_g711);
        assert_eq!(cfg.s8_pause_secs, 2);
        assert_eq!(cfg.carrier_loss_ds, 14);
        assert_eq!(cfg.mtu, 576);

        // Runtime transport/bridge/headless flags preserved.
        assert!(cfg.headless);
        assert!(cfg.no_tun);
        assert!(cfg.virtual_wire);
        assert_eq!(cfg.audio_udp_bind.as_deref(), Some("127.0.0.1:19401"));
        assert_eq!(cfg.audio_udp_peer.as_deref(), Some("127.0.0.1:19402"));
        assert!(cfg.udp_g711);
        assert_eq!(cfg.at_tcp.as_deref(), Some("127.0.0.1:19423"));
        assert_eq!(cfg.record_wav, Some(PathBuf::from("/tmp/rec.wav")));
    }

    #[test]
    fn resolve_profile_path_and_no_profile_flag_behave_cleanly() {
        if let Some(p) = resolve_profile_path() {
            assert_eq!(
                p.file_name().and_then(|n| n.to_str()),
                Some(PROFILE_FILE_NAME)
            );
            assert_eq!(
                p.parent().and_then(|d| d.file_name()).and_then(|n| n.to_str()),
                Some(PROFILE_DIR_NAME)
            );
        }

        let raw: Vec<String> = vec!["modem-tun".into(), "--no-profile".into()];
        let cli = CliArgs::parse_from(&raw);
        let mut cfg = AppConfig::from_cli(cli.clone());
        assert!(!cfg.load_profile);
        assert!(apply_saved_profile_with_cli_overrides(&mut cfg, &cli, &raw).is_none());
    }
}
