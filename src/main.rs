//! `modem-tun`: IP-over-Audio acoustic/virtual dial-up modem demo for macOS.

mod at;
mod audio;
mod config;
mod dsp;
mod engine;
mod gui;
mod net;
mod telemetry;

use std::time::Duration;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::config::{AppConfig, CliArgs};
use crate::engine::ModemEngine;

fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .init();

    let cli = CliArgs::parse();
    let config = AppConfig::from_cli(cli);
    let headless = config.headless;

    let mut engine = ModemEngine::new(config);

    if headless {
        tracing::info!("Running in headless CLI mode (press Ctrl+C to hang up)");
        if let Err(e) = engine.connect() {
            tracing::error!("Failed to connect modem engine: {}", e);
            std::process::exit(1);
        }
        loop {
            std::thread::sleep(Duration::from_secs(2));
            let snap = engine.telemetry.snapshot();
            if let Some(ref nb) = snap.node_b {
                tracing::info!(
                    "STATE={} | A(tx={} rx={} crc_err={} evm={:.1}%) | B(tx={} rx={} crc_err={} evm={:.1}%)",
                    snap.link_state.label(),
                    snap.node_a.tx_packets,
                    snap.node_a.rx_packets,
                    snap.node_a.crc_errors,
                    snap.node_a.evm_rms_percent,
                    nb.tx_packets,
                    nb.rx_packets,
                    nb.crc_errors,
                    nb.evm_rms_percent,
                );
            } else {
                tracing::info!(
                    "STATE={} | tx={} rx={} crc_err={} evm={:.1}%",
                    snap.link_state.label(),
                    snap.node_a.tx_packets,
                    snap.node_a.rx_packets,
                    snap.node_a.crc_errors,
                    snap.node_a.evm_rms_percent,
                );
            }
        }
    } else if let Err(e) = gui::run_gui(engine) {
        tracing::error!("GUI error: {}", e);
        std::process::exit(1);
    }
}
