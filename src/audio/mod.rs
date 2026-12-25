//! Audio backend abstraction supporting native macOS CoreAudio (`BlackHole 2ch` and real
//! soundcards) plus an in-memory 48 kHz Virtual Wire channel simulator with live SNR noise.

pub mod coreaudio;
pub mod virtual_wire;

use ringbuf::traits::Split;
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::Arc;

/// Capacity of each lock-free audio ring buffer (~2 seconds at 48 kHz).
pub const AUDIO_RING_CAPACITY: usize = 96_000;

/// Real-time lock-free PCM endpoints handed to the DSP TX/RX worker threads.
pub struct AudioEndpoints {
    /// Channel 0 TX producer (Caller TX).
    pub tx_ch0: HeapProd<f32>,
    /// Channel 1 TX producer (Answerer TX).
    pub tx_ch1: HeapProd<f32>,
    /// Channel 0 RX consumer (captured audio from Ch 0 -> Answerer RX).
    pub rx_ch0: HeapCons<f32>,
    /// Channel 1 RX consumer (captured audio from Ch 1 -> Caller RX).
    pub rx_ch1: HeapCons<f32>,
}

/// Shared live audio parameters modified safely from the ImGui thread without locking callbacks.
#[derive(Clone)]
pub struct LiveAudioParams {
    pub monitor_enabled: Arc<AtomicBool>,
    pub monitor_volume_bits: Arc<AtomicU32>,
    pub snr_db_bits: Arc<AtomicU32>,
    pub pstn_filter_enabled: Arc<AtomicBool>,
}

impl LiveAudioParams {
    pub fn new(
        monitor_enabled: bool,
        monitor_volume: f32,
        snr_db: f32,
        pstn_filter_enabled: bool,
    ) -> Self {
        Self {
            monitor_enabled: Arc::new(AtomicBool::new(monitor_enabled)),
            monitor_volume_bits: Arc::new(AtomicU32::new(monitor_volume.clamp(0.0, 1.0).to_bits())),
            snr_db_bits: Arc::new(AtomicU32::new(snr_db.clamp(0.0, 60.0).to_bits())),
            pstn_filter_enabled: Arc::new(AtomicBool::new(pstn_filter_enabled)),
        }
    }

    pub fn get_pstn_filter(&self) -> bool {
        self.pstn_filter_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_pstn_filter(&self, v: bool) {
        self.pstn_filter_enabled
            .store(v, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn get_monitor_enabled(&self) -> bool {
        self.monitor_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_monitor_enabled(&self, v: bool) {
        self.monitor_enabled
            .store(v, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn get_monitor_volume(&self) -> f32 {
        f32::from_bits(
            self.monitor_volume_bits
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    pub fn set_monitor_volume(&self, v: f32) {
        self.monitor_volume_bits.store(
            v.clamp(0.0, 1.0).to_bits(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub fn get_snr_db(&self) -> f32 {
        f32::from_bits(
            self.snr_db_bits
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    pub fn set_snr_db(&self, v: f32) {
        self.snr_db_bits.store(
            v.clamp(0.0, 60.0).to_bits(),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
}

/// Helper allocating the paired lock-free SPSC queues between audio callbacks and DSP workers.
#[allow(clippy::type_complexity)]
pub(crate) fn allocate_ring_pairs() -> (
    AudioEndpoints,
    HeapCons<f32>,
    HeapCons<f32>,
    HeapProd<f32>,
    HeapProd<f32>,
) {
    let (tx0_p, tx0_c) = HeapRb::<f32>::new(AUDIO_RING_CAPACITY).split();
    let (tx1_p, tx1_c) = HeapRb::<f32>::new(AUDIO_RING_CAPACITY).split();
    let (rx0_p, rx0_c) = HeapRb::<f32>::new(AUDIO_RING_CAPACITY).split();
    let (rx1_p, rx1_c) = HeapRb::<f32>::new(AUDIO_RING_CAPACITY).split();

    let endpoints = AudioEndpoints {
        tx_ch0: tx0_p,
        tx_ch1: tx1_p,
        rx_ch0: rx0_c,
        rx_ch1: rx1_c,
    };
    (endpoints, tx0_c, tx1_c, rx0_p, rx1_p)
}

/// Active running audio backend handle; dropping it cleanly stops streams / threads.
#[allow(dead_code)]
pub enum ActiveAudioHandle {
    CoreAudio(coreaudio::CoreAudioSession),
    VirtualWire(virtual_wire::VirtualWireSession),
}
