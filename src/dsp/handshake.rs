//! Procedural retro dial-up modem handshake synthesizer (dial tone, DTMF dialing,
//! ringback, V.25 2100 Hz answer tone with phase reversals, and negotiation warble).

use std::f32::consts::TAU;

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::dsp::SAMPLE_RATE;

/// Default phone number dialed during the retro modem handshake sequence.
pub const DIAL_NUMBER: &str = "1145141919";

/// Standard ITU-T Q.23 DTMF `(row_hz, col_hz)` tone pairs.
fn dtmf_freqs(digit: char) -> Option<(f32, f32)> {
    match digit {
        '1' => Some((697.0, 1209.0)),
        '2' => Some((697.0, 1336.0)),
        '3' => Some((697.0, 1477.0)),
        '4' => Some((770.0, 1209.0)),
        '5' => Some((770.0, 1336.0)),
        '6' => Some((770.0, 1477.0)),
        '7' => Some((852.0, 1209.0)),
        '8' => Some((852.0, 1336.0)),
        '9' => Some((852.0, 1477.0)),
        '*' => Some((941.0, 1209.0)),
        '0' => Some((941.0, 1336.0)),
        '#' => Some((941.0, 1477.0)),
        _ => None,
    }
}

/// Generate a ~3.8-second nostalgic dial-up handshake PCM sequence at 48 kHz mono.
pub fn synthesize_dialup_handshake() -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let mut out = Vec::with_capacity(SAMPLE_RATE as usize * 5);

    // 1. Dial tone (350 Hz + 440 Hz, 320 ms).
    append_dual_tone(&mut out, 350.0, 440.0, 0.32, 0.36, sr);
    append_silence(&mut out, 0.08, sr);

    // 2. DTMF dialing sequence ("1145141919").
    for ch in DIAL_NUMBER.chars() {
        if let Some((f1, f2)) = dtmf_freqs(ch) {
            append_dual_tone(&mut out, f1, f2, 0.072, 0.40, sr);
            append_silence(&mut out, 0.042, sr);
        }
    }
    append_silence(&mut out, 0.14, sr);

    // 3. Brief ringback tone (440 Hz + 480 Hz, 380 ms).
    append_dual_tone(&mut out, 440.0, 480.0, 0.38, 0.34, sr);
    append_silence(&mut out, 0.14, sr);

    // 4. V.25 / CED Answer Tone: 2100 Hz with 180-degree phase reversals every 180 ms (540 ms).
    let ced_samples = (0.54 * sr) as usize;
    let flip_interval = (0.18 * sr) as usize;
    for i in 0..ced_samples {
        let sign = if (i / flip_interval).is_multiple_of(2) {
            1.0
        } else {
            -1.0
        };
        let env = edge_envelope(i, ced_samples, 160);
        let s = (TAU * 2100.0 * i as f32 / sr).sin() * 0.40 * sign * env;
        out.push(s);
    }

    // 5. V.22bis / V.34-style FSK negotiation chirps (480 ms).
    let chirp_freqs: [f32; 8] = [1200.0, 2400.0, 1650.0, 1850.0, 980.0, 2225.0, 1400.0, 2600.0];
    let mut phase = 0.0f32;
    let sym_samples = (0.015 * sr) as usize;
    for step in 0..32 {
        let f = chirp_freqs[(step * 5 + 3) % chirp_freqs.len()];
        let dphi = TAU * f / sr;
        for _ in 0..sym_samples {
            out.push(phase.sin() * 0.38);
            phase = (phase + dphi) % TAU;
        }
    }

    // 6. V.90-style training scrambler burst (650 ms).
    let mut rng = StdRng::seed_from_u64(0x5690_1998);
    let noise_samples = (0.65 * sr) as usize;
    let mut lp = 0.0f32;
    let mut hp_prev_x = 0.0f32;
    let mut hp_prev_y = 0.0f32;
    for i in 0..noise_samples {
        let white: f32 = rng.gen_range(-1.0..1.0);
        // Simple telephone-band filter (~400 Hz .. 3400 Hz).
        lp += 0.35 * (white - lp);
        let hp = 0.92 * (hp_prev_y + lp - hp_prev_x);
        hp_prev_x = lp;
        hp_prev_y = hp;

        // Subtle dual carrier undertone underneath the training noise.
        let carrier = (TAU * 1800.0 * i as f32 / sr).sin() * 0.11
            + (TAU * 2400.0 * i as f32 / sr).sin() * 0.07;
        let env = edge_envelope(i, noise_samples, 480);
        out.push((hp * 0.52 + carrier) * env);
    }

    // Short crisp "connected" high chirp (90 ms).
    append_dual_tone(&mut out, 1800.0, 2400.0, 0.09, 0.30, sr);
    append_silence(&mut out, 0.08, sr);
    out
}

fn append_dual_tone(out: &mut Vec<f32>, f1: f32, f2: f32, secs: f32, amp: f32, sr: f32) {
    let count = (secs * sr) as usize;
    let ramp = (0.004 * sr) as usize;
    for i in 0..count {
        let env = edge_envelope(i, count, ramp);
        let s =
            ((TAU * f1 * i as f32 / sr).sin() + (TAU * f2 * i as f32 / sr).sin()) * 0.5 * amp * env;
        out.push(s);
    }
}

fn append_silence(out: &mut Vec<f32>, secs: f32, sr: f32) {
    out.extend(std::iter::repeat_n(0.0f32, (secs * sr) as usize));
}

#[inline]
fn edge_envelope(idx: usize, total: usize, ramp: usize) -> f32 {
    if ramp == 0 || total == 0 {
        return 1.0;
    }
    let r = ramp.min(total / 2);
    if idx < r {
        idx as f32 / r as f32
    } else if idx >= total - r {
        (total - 1 - idx) as f32 / r as f32
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DuplexMode, ModemPreset};
    use crate::dsp::fsk::{CpfskDemodulator, FskProfile};

    #[test]
    fn handshake_never_false_triggers_demodulator() {
        let sfx = synthesize_dialup_handshake();
        assert!(sfx.len() > SAMPLE_RATE as usize * 3);
        let profile = FskProfile::for_band(ModemPreset::Turbo4800, DuplexMode::StereoSplit, false);
        let mut demod = CpfskDemodulator::new(profile);
        let out = demod.process_samples(&sfx);
        assert!(
            out.frames.is_empty(),
            "Handshake SFX must not falsely decode as an IP frame"
        );
    }
}
