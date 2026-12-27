//! Lock-free 48 kHz 16-bit stereo PCM WAV recorder.
//!
//! Audio callbacks push fixed-size stereo blocks via [`WavTap::push_stereo`] into a bounded
//! channel with zero heap allocations and zero blocking. A dedicated writer thread streams
//! interleaved `i16` LE frames to disk and finalizes the 44-byte RIFF/WAVE header on [`Drop`].

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crossbeam_channel::{bounded, Sender};

use crate::dsp::SAMPLE_RATE;

/// Frames per fixed-size stack chunk (`5 ms` at `48 kHz`).
const CHUNK_FRAMES: usize = 240;
/// Bounded queue depth (`512 * 5 ms ~= 2.56 s` buffering before silently dropping).
const QUEUE_CAPACITY: usize = 512;

struct WavChunk {
    /// Number of stereo frames in `samples[..frames * 2]`; `0` signals graceful shutdown.
    frames: usize,
    samples: [i16; CHUNK_FRAMES * 2],
}

/// Cloneable non-blocking stereo tap handed to audio backends.
#[derive(Clone)]
pub struct WavTap {
    tx: Sender<WavChunk>,
    stop: Arc<AtomicBool>,
}

impl WavTap {
    /// Push stereo 48 kHz slices (`ch0`, `ch1`) into the background WAV writer without blocking.
    ///
    /// If the writer channel is full or the recorder is shutting down, frames are dropped silently
    /// so real-time audio callbacks never stall.
    pub fn push_stereo(&self, ch0: &[f32], ch1: &[f32]) {
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        let total = ch0.len().min(ch1.len());
        let mut offset = 0;
        while offset < total {
            let n = (total - offset).min(CHUNK_FRAMES);
            let mut chunk = WavChunk {
                frames: n,
                samples: [0i16; CHUNK_FRAMES * 2],
            };
            for i in 0..n {
                let s0 = (ch0[offset + i].clamp(-1.0, 1.0) * 32_767.0).round() as i16;
                let s1 = (ch1[offset + i].clamp(-1.0, 1.0) * 32_767.0).round() as i16;
                chunk.samples[i * 2] = s0;
                chunk.samples[i * 2 + 1] = s1;
            }
            if self.tx.try_send(chunk).is_err() {
                break;
            }
            offset += n;
        }
    }
}

/// Active WAV recording handle; dropping flushes all queued audio and finalizes the RIFF header.
pub struct WavRecorder {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    ctrl_tx: Sender<WavChunk>,
    frames_written: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
}

impl WavRecorder {
    /// Path of the output WAV file being recorded.
    #[allow(dead_code)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Number of stereo frames written to disk so far.
    #[allow(dead_code)]
    pub fn frames_written(&self) -> u64 {
        self.frames_written.load(Ordering::Relaxed)
    }
}

impl Drop for WavRecorder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.ctrl_tx.try_send(WavChunk {
            frames: 0,
            samples: [0; CHUNK_FRAMES * 2],
        });
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn build_wav_header(sample_rate: u32, channels: u16, bits_per_sample: u16, data_bytes: u32) -> [u8; 44] {
    let block_align = channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * block_align as u32;
    let riff_size = 36u32.saturating_add(data_bytes);

    let mut hdr = [0u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&riff_size.to_le_bytes());
    hdr[8..12].copy_from_slice(b"WAVE");
    hdr[12..16].copy_from_slice(b"fmt ");
    hdr[16..20].copy_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    hdr[20..22].copy_from_slice(&1u16.to_le_bytes()); // AudioFormat = 1 (linear PCM)
    hdr[22..24].copy_from_slice(&channels.to_le_bytes());
    hdr[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    hdr[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    hdr[32..34].copy_from_slice(&block_align.to_le_bytes());
    hdr[34..36].copy_from_slice(&bits_per_sample.to_le_bytes());
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    hdr
}

/// Start a lock-free 48 kHz 16-bit stereo PCM WAV recorder writing to `path`.
pub fn start_wav_recorder(path: &Path) -> Result<(WavRecorder, WavTap), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create WAV directory '{}': {}", parent.display(), e))?;
        }
    }

    let file = File::create(path)
        .map_err(|e| format!("Failed to create WAV file '{}': {}", path.display(), e))?;
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    let init_header = build_wav_header(SAMPLE_RATE, 2, 16, 0);
    writer
        .write_all(&init_header)
        .map_err(|e| format!("Failed to write initial WAV header '{}': {}", path.display(), e))?;

    let (tx, rx) = bounded::<WavChunk>(QUEUE_CAPACITY);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = stop.clone();
    let frames_written = Arc::new(AtomicU64::new(0));
    let frames_worker = frames_written.clone();
    let path_owned = path.to_path_buf();

    let worker = thread::Builder::new()
        .name("wav-recorder".to_string())
        .spawn(move || {
            let mut data_bytes: u64 = 0;
            let mut raw_buf = [0u8; CHUNK_FRAMES * 4];
            let max_wav_data: u64 = (u32::MAX - 36) as u64;

            let mut write_chunk = |chunk: WavChunk| -> bool {
                let byte_len = chunk.frames * 4;
                if data_bytes.saturating_add(byte_len as u64) > max_wav_data {
                    return false;
                }
                for i in 0..(chunk.frames * 2) {
                    let b = chunk.samples[i].to_le_bytes();
                    raw_buf[i * 2] = b[0];
                    raw_buf[i * 2 + 1] = b[1];
                }
                if writer.write_all(&raw_buf[..byte_len]).is_err() {
                    return false;
                }
                data_bytes += byte_len as u64;
                frames_worker.fetch_add(chunk.frames as u64, Ordering::Relaxed);
                true
            };

            loop {
                match rx.recv() {
                    Ok(chunk) if chunk.frames > 0 => {
                        if !write_chunk(chunk) {
                            break;
                        }
                        if stop_worker.load(Ordering::Acquire) {
                            // Drain any remaining queued audio chunks before finalizing.
                            while let Ok(c) = rx.try_recv() {
                                if c.frames > 0 && !write_chunk(c) {
                                    break;
                                }
                            }
                            break;
                        }
                    }
                    Ok(_) => {
                        while let Ok(c) = rx.try_recv() {
                            if c.frames > 0 && !write_chunk(c) {
                                break;
                            }
                        }
                        break;
                    }
                    Err(_) => break,
                }
            }

            // Flush buffered PCM data and seek back to finalize exact RIFF & data chunk sizes.
            let _ = writer.flush();
            let final_data = data_bytes.min(max_wav_data) as u32;
            let final_riff = 36u32.saturating_add(final_data);
            if let Ok(mut file) = writer.into_inner() {
                let _ = file.seek(SeekFrom::Start(4));
                let _ = file.write_all(&final_riff.to_le_bytes());
                let _ = file.seek(SeekFrom::Start(40));
                let _ = file.write_all(&final_data.to_le_bytes());
                let _ = file.flush();
            }
        })
        .map_err(|e| format!("Failed to spawn WAV writer thread: {}", e))?;

    let tap = WavTap {
        tx: tx.clone(),
        stop: stop.clone(),
    };
    let recorder = WavRecorder {
        path: path_owned,
        stop,
        ctrl_tx: tx,
        frames_written,
        worker: Some(worker),
    };
    Ok((recorder, tap))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_recorder_writes_valid_riff_pcm_header_and_samples() {
        let unique = format!(
            "modem_tun_wav_test_{}_{}.wav",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let path = std::env::temp_dir().join(unique);

        // 512 frames (> CHUNK_FRAMES = 240) exercising multi-chunk splitting and clamping.
        let mut ch0 = Vec::with_capacity(512);
        let mut ch1 = Vec::with_capacity(512);
        for i in 0..512 {
            let t = i as f32 / 48_000.0;
            ch0.push((std::f32::consts::TAU * 1_000.0 * t).sin() * 0.75);
            ch1.push((std::f32::consts::TAU * 2_400.0 * t).cos() * 0.50);
        }
        ch0[0] = 1.25; // clamps to +1.0 -> 32767
        ch1[0] = -1.25; // clamps to -1.0 -> -32767

        {
            let (rec, tap) = start_wav_recorder(&path).expect("start_wav_recorder failed");
            tap.push_stereo(&ch0[..300], &ch1[..300]);
            tap.push_stereo(&ch0[300..], &ch1[300..]);
            drop(tap);
            // Drop `rec` to flush and finalize RIFF header.
            drop(rec);
        }

        let bytes = std::fs::read(&path).expect("read recorded WAV");
        let _ = std::fs::remove_file(&path);

        let expected_data_bytes = (512 * 4) as u32;
        assert_eq!(bytes.len(), 44 + expected_data_bytes as usize);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            36 + expected_data_bytes
        );
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(bytes[20..22].try_into().unwrap()), 1); // PCM
        assert_eq!(u16::from_le_bytes(bytes[22..24].try_into().unwrap()), 2); // Stereo
        assert_eq!(
            u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            48_000
        );
        assert_eq!(
            u32::from_le_bytes(bytes[28..32].try_into().unwrap()),
            192_000
        );
        assert_eq!(u16::from_le_bytes(bytes[32..34].try_into().unwrap()), 4);
        assert_eq!(u16::from_le_bytes(bytes[34..36].try_into().unwrap()), 16);
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes(bytes[40..44].try_into().unwrap()),
            expected_data_bytes
        );

        for i in 0..512 {
            let base = 44 + i * 4;
            let got0 = i16::from_le_bytes(bytes[base..base + 2].try_into().unwrap());
            let got1 = i16::from_le_bytes(bytes[base + 2..base + 4].try_into().unwrap());
            let exp0 = (ch0[i].clamp(-1.0, 1.0) * 32_767.0).round() as i16;
            let exp1 = (ch1[i].clamp(-1.0, 1.0) * 32_767.0).round() as i16;
            assert_eq!(got0, exp0, "ch0 sample mismatch at frame {}", i);
            assert_eq!(got1, exp1, "ch1 sample mismatch at frame {}", i);
        }
    }
}
