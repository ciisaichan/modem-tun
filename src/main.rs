//! `modem-tun`: Cross-platform IP-over-Audio acoustic & wideband dial-up modem
//! (Bell 103..V.32, V.X1 HyperBand, V.X2 HyperOFDM, Dear ImGui cockpit & Headless CLI).

mod at;
mod audio;
mod config;
mod dsp;
mod engine;
mod gui;
mod headless;
mod net;
mod telemetry;

use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::config::profile_store::apply_saved_profile_with_cli_overrides;
use crate::config::{AppConfig, CliArgs};
use crate::engine::ModemEngine;

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().collect();
    let cli = CliArgs::parse_from(&raw_args);

    // Handle `--list-devices` immediately before tracing noise, TUN validation, or GUI init.
    if cli.list_devices {
        headless::print_audio_devices();
        return ExitCode::SUCCESS;
    }

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .init();

    let mut config = AppConfig::from_cli(cli.clone());
    let loaded_profile = apply_saved_profile_with_cli_overrides(&mut config, &cli, &raw_args);

    if !config.no_tun {
        if let Err(err) = config.validate_network() {
            eprintln!("Invalid network configuration: {}", err);
            eprintln!(
                "Hint: check --local-ip / --peer-ip / --mtu, or pass --no-tun for dry-run mode."
            );
            return ExitCode::FAILURE;
        }
    }

    let mut engine = ModemEngine::new(config);
    if let Some(ref path) = loaded_profile {
        engine
            .telemetry
            .push_log(format!("Loaded saved profile from {}", path.display()));
    }
    if let Err(err) = engine.start_at_bridge() {
        eprintln!("Failed to start external AT bridge: {}", err);
        return ExitCode::FAILURE;
    }

    if engine.config.headless {
        headless::run_headless(engine)
    } else if let Err(err) = gui::run_gui(engine) {
        eprintln!();
        eprintln!("modem-tun could not start in default GUI mode:");
        eprintln!("  {}", err);
        eprintln!();
        eprintln!(
            "GUI mode is the default and requires a graphical display and GPU (or software fallback)."
        );
        eprintln!(
            "On headless servers, SSH sessions, or GPU-less VMs, use Headless CLI mode instead:"
        );
        eprintln!();
        eprintln!("  # 1. Discover available audio devices:");
        eprintln!("  modem-tun --list-devices");
        eprintln!();
        eprintln!(
            "  # 2. Dry-run DSP test over built-in Virtual Wire (no root or audio cable required):"
        );
        eprintln!("  modem-tun --headless --preset vx2 --virtual-wire --no-tun");
        eprintln!();
        eprintln!("  # 3. Full IP-over-Audio loopback with virtual TUN (requires elevated privileges):");
        eprintln!("  sudo modem-tun loopback --headless --preset vx2 --mtu 1500");
        eprintln!();
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
