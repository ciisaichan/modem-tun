//! Realistic multi-tap acoustic room + OS latency channel simulator.

use crate::dsp::SAMPLE_RATE;

/// Realistic multi-tap acoustic room + OS latency channel simulator (used by Virtual Wire and tests).
///
/// Models a bulk OS buffer delay (`bulk_delay_samples`) followed by direct acoustic path, discrete
/// early wall/desk reflections, and an exponentially decaying diffuse reverberation tail.
#[derive(Clone, Debug)]
pub struct RoomEchoChannel {
    taps: Vec<(usize, f32)>,
    ring: Vec<f32>,
    write_pos: usize,
    mask: usize,
}

impl RoomEchoChannel {
    /// Construct a deterministic realistic room impulse response with given `bulk_delay_ms`
    /// (`0..=80 ms`), overall acoustic coupling `gain` (e.g. `0.72`), and optional polarity inversion.
    pub fn realistic_room(bulk_delay_ms: f32, gain: f32, invert_polarity: bool) -> Self {
        let d0 = ((bulk_delay_ms.clamp(0.0, 80.0) / 1000.0) * SAMPLE_RATE as f32).round() as usize;
        let sign = if invert_polarity { -1.0 } else { 1.0 };

        // Direct path + 6 discrete early reflections + 24 sparse diffuse reverb taps out to +26 ms.
        let mut raw_taps: Vec<(usize, f32)> = vec![
            (d0, 0.72),
            (d0 + 2, -0.14), // Fractional acoustic / ADC group-delay dispersion
            (d0 + 5, 0.08),
            (d0 + 84, -0.26),  // +1.75 ms desk bounce
            (d0 + 198, 0.19),  // +4.12 ms monitor/laptop lid
            (d0 + 356, -0.13), // +7.42 ms side wall
            (d0 + 542, 0.095), // +11.29 ms ceiling
            (d0 + 768, -0.065), // +16.00 ms rear wall
            (d0 + 980, 0.042),  // +20.42 ms second bounce
            (d0 + 1210, -0.024), // +25.21 ms late tail
        ];
        // Add subtle dense early-reverb texture taps.
        let mut lfsr: u32 = 0x51A7_9E31;
        for step in 0..20 {
            lfsr = lfsr.wrapping_mul(1664525).wrapping_add(1013904223);
            let off = 40 + step * 58 + ((lfsr >> 16) as usize % 31);
            let decay = (-((off as f32) / 420.0)).exp();
            let pol = if (lfsr & 1) == 0 { 1.0 } else { -1.0 };
            raw_taps.push((d0 + off, pol * 0.045 * decay));
        }

        // Normalize total L2 energy so `gain` accurately represents the acoustic coupling factor.
        let energy: f32 = raw_taps.iter().map(|&(_, a)| a * a).sum();
        let norm = (gain / energy.sqrt().max(1e-6)) * sign;
        for (_, a) in &mut raw_taps {
            *a *= norm;
        }

        let max_tap = raw_taps.iter().map(|&(idx, _)| idx).max().unwrap_or(0);
        let cap = (max_tap + 64).next_power_of_two().max(256);
        Self {
            taps: raw_taps,
            ring: vec![0.0; cap],
            write_pos: 0,
            mask: cap - 1,
        }
    }

    /// Mild direct-path acoustic coupling with bulk propagation delay (`bulk_delay_ms`) and
    /// realistic `< 1 ms` microphone/speaker dispersion (models far-end arrival across a desk).
    pub fn direct_acoustic_path(bulk_delay_ms: f32, gain: f32) -> Self {
        let d0 = ((bulk_delay_ms.clamp(0.0, 80.0) / 1000.0) * SAMPLE_RATE as f32).round() as usize;
        let mut raw_taps = vec![(d0, 0.96f32), (d0 + 3, -0.08), (d0 + 18, 0.05)];
        let energy: f32 = raw_taps.iter().map(|&(_, a)| a * a).sum();
        let norm = gain / energy.sqrt().max(1e-6);
        for (_, a) in &mut raw_taps {
            *a *= norm;
        }
        let max_tap = raw_taps.iter().map(|&(idx, _)| idx).max().unwrap_or(0);
        let cap = (max_tap + 64).next_power_of_two().max(256);
        Self {
            taps: raw_taps,
            ring: vec![0.0; cap],
            write_pos: 0,
            mask: cap - 1,
        }
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        self.ring[self.write_pos] = x;
        let mut acc = 0.0f32;
        for &(delay, amp) in &self.taps {
            let idx = self.write_pos.wrapping_sub(delay) & self.mask;
            acc += self.ring[idx] * amp;
        }
        self.write_pos = (self.write_pos + 1) & self.mask;
        acc
    }
}
