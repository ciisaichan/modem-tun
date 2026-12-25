//! Dynamic Seamless Rate Adaptation (SRA) controller for `V.X2 HyperOFDM`.

use std::time::{Duration, Instant};

use crate::config::Vx2Profile;
use crate::dsp::modem::ChannelDiagSample;

use super::is_wideband_profile;

/// Dynamic Seamless Rate Adaptation (SRA) controller for one `V.X2 HyperOFDM` RX direction.
///
/// Tracks per-subband EMA SNR & attenuation from every incoming frame's full-band LTS + data EVM,
/// stepping down rapidly when noise/interference strikes and climbing back up conservatively with
/// `+3.0 dB` hysteresis once the channel recovers — with zero re-handshaking and zero desync.
pub struct SraController {
    wideband: bool,
    initialized: bool,
    pub ema_snr_db: [f32; 8],
    pub ema_atten_db: [f32; 8],
    pub current_peer_profile: Vx2Profile,
    consecutive_crc_errs: u32,
    clean_up_streak: u32,
    last_switch_req: Option<Instant>,
}

impl SraController {
    pub fn new(initial_profile: Vx2Profile) -> Self {
        Self {
            wideband: is_wideband_profile(&initial_profile),
            initialized: false,
            ema_snr_db: [0.0; 8],
            ema_atten_db: [0.0; 8],
            current_peer_profile: initial_profile,
            consecutive_crc_errs: 0,
            clean_up_streak: 0,
            last_switch_req: None,
        }
    }

    fn qam_min_snr(bits: u8) -> f32 {
        match bits {
            10 => 35.5,
            8 => 29.0,
            6 => 22.0,
            4 => 15.0,
            2 => 7.5,
            _ => 0.0,
        }
    }

    /// Feed one received frame's [`ChannelDiagSample`]; returns `Some(new_profile)` whenever
    /// the peer TX should seamlessly adapt its modulation profile.
    pub fn update(&mut self, diag: &ChannelDiagSample, now: Instant) -> Option<Vx2Profile> {
        self.current_peer_profile = diag.rx_profile;

        if !self.initialized {
            self.ema_snr_db = diag.subband_snr_db;
            self.ema_atten_db = diag.subband_atten_db;
            self.initialized = true;
        } else {
            for i in 0..8 {
                // Fast attack when SNR drops, smooth recovery when SNR rises.
                let alpha = if diag.subband_snr_db[i] < self.ema_snr_db[i] {
                    0.45
                } else {
                    0.28
                };
                self.ema_snr_db[i] =
                    self.ema_snr_db[i] * (1.0 - alpha) + diag.subband_snr_db[i] * alpha;
                self.ema_atten_db[i] =
                    self.ema_atten_db[i] * 0.75 + diag.subband_atten_db[i] * 0.25;
            }
        }

        if diag.crc_ok {
            self.consecutive_crc_errs = 0;
        } else {
            self.consecutive_crc_errs = self.consecutive_crc_errs.saturating_add(1);
            self.clean_up_streak = 0;
        }

        let mut eff_atten = self.ema_atten_db;
        if !self.wideband {
            for a in &mut eff_atten[1..] {
                *a = 60.0;
            }
        }

        let cur = self.current_peer_profile;
        let cur_bps = cur.net_bitrate_bps();

        // 1. Fast Step-Down on CRC burst or active subband SNR falling >2.0 dB below QAM margin.
        let down_cooldown_ok = self
            .last_switch_req
            .map(|t| now.duration_since(t) >= Duration::from_millis(300))
            .unwrap_or(true);

        if down_cooldown_ok {
            let mut margin_breached = false;
            for i in 0..8 {
                let b = cur.subband_bits[i];
                if b > 0
                    && (self.ema_snr_db[i] < Self::qam_min_snr(b) - 2.0 || eff_atten[i] > 20.5)
                {
                    margin_breached = true;
                    break;
                }
            }

            if self.consecutive_crc_errs >= 2 || margin_breached {
                let backed_off = if self.consecutive_crc_errs >= 2 {
                    self.ema_snr_db.map(|s| (s - 2.0).max(0.0))
                } else {
                    self.ema_snr_db
                };
                let mut target = Vx2Profile::from_subband_snrs(&backed_off, &eff_atten);
                if self.consecutive_crc_errs >= 2 && target.net_bitrate_bps() >= cur_bps {
                    target = cur.step_down_one_notch();
                }
                if target != cur && target.net_bitrate_bps() < cur_bps {
                    self.last_switch_req = Some(now);
                    self.consecutive_crc_errs = 0;
                    self.clean_up_streak = 0;
                    return Some(target);
                }
            }
        }

        // 2. Conservative Step-Up: require +3.0 dB hysteresis margin for 3 consecutive clean frames!
        if diag.crc_ok {
            let up_snr = self.ema_snr_db.map(|s| (s - 3.0).max(0.0));
            let up_target = Vx2Profile::from_subband_snrs(&up_snr, &eff_atten);
            if up_target.net_bitrate_bps() > cur_bps {
                self.clean_up_streak += 1;
                let up_cooldown_ok = self
                    .last_switch_req
                    .map(|t| now.duration_since(t) >= Duration::from_millis(900))
                    .unwrap_or(true);
                if self.clean_up_streak >= 3 && up_cooldown_ok {
                    self.last_switch_req = Some(now);
                    self.clean_up_streak = 0;
                    return Some(up_target);
                }
            } else {
                self.clean_up_streak = 0;
            }
        }

        None
    }
}
