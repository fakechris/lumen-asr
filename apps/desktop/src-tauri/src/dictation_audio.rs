//! Optional disk-backed recording for streamed dictation. The live channel
//! may drop packets under pressure. Only the finalized WAV is authoritative.
use lumen_asr::{AudioCapture, CaptureResult, LiveChunk, LiveTap, MeetingRecorder};
use parking_lot::Mutex;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub struct DictationAudio {
    inner: AudioCapture,
    tap: Mutex<Option<LiveTap>>,
    active: Mutex<Option<Recording>>,
}

struct Recording {
    recorder: MeetingRecorder,
    file: File,
    _dir: tempfile::TempDir,
    rms: Arc<AtomicU32>,
    closing: Arc<AtomicBool>,
    bridge: Option<JoinHandle<usize>>,
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Release);
        if let Some(bridge) = self.bridge.take() {
            let _ = bridge.join();
        }
    }
}

impl std::ops::Deref for DictationAudio {
    type Target = AudioCapture;
    fn deref(&self) -> &AudioCapture {
        &self.inner
    }
}

impl Default for DictationAudio {
    fn default() -> Self {
        Self {
            inner: AudioCapture::new(),
            tap: Mutex::default(),
            active: Mutex::default(),
        }
    }
}

impl DictationAudio {
    pub fn is_recording(&self) -> bool {
        self.active.lock().is_some() || self.inner.is_recording()
    }

    pub fn latest_rms(&self) -> Option<f32> {
        if let Some(active) = self.active.lock().as_ref() {
            return Some(f32::from_bits(active.rms.load(Ordering::Relaxed)));
        }
        self.inner.latest_rms()
    }

    pub fn set_live_tap(&self, tap: Option<LiveTap>) {
        *self.tap.lock() = tap.clone();
        self.inner.set_live_tap(tap);
    }

    pub fn begin(&self, device: Option<String>, spool: bool) -> Result<(), String> {
        self.inner.set_device(device.clone());
        let tap = self.tap.lock().clone();
        if !spool || self.inner.silero_vad_active() || tap.is_none() {
            return self.inner.start().map_err(|e| e.to_string());
        }
        let mut slot = self.active.lock();
        if slot.is_some() || self.inner.is_recording() {
            return Err("already recording".into());
        }
        let mut builder = tempfile::Builder::new();
        builder.prefix("dictation-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir().map_err(|e| e.to_string())?;
        let path = dir.path().join("audio.wav");
        let recorder = MeetingRecorder::new();
        let (sink, rx) = lumen_asr::live_tap_channel("mic", Instant::now(), 64);
        let rate = recorder
            .start_with_sink(device, path.clone(), Some(sink))
            .map_err(|e| e.to_string())?;
        let file = File::open(&path).map_err(|e| e.to_string())?;
        // Unlink while open so process termination cannot strand voice data.
        #[cfg(unix)]
        std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        let rms = Arc::new(AtomicU32::new(0));
        let level = rms.clone();
        let closing = Arc::new(AtomicBool::new(false));
        let done = closing.clone();
        let bridge = std::thread::Builder::new()
            .name("dictation-audio".into())
            .spawn(move || {
                let mut seen = 0;
                loop {
                    match rx.recv_timeout(Duration::from_millis(15)) {
                        Ok(packet) => {
                            let samples = packet.samples;
                            seen += samples.len();
                            let (rms, _) = crate::session_debug::audio_stats(&samples);
                            level.store(rms.to_bits(), Ordering::Relaxed);
                            if let Some(sender) = &tap {
                                let _ = sender.try_send(LiveChunk {
                                    samples,
                                    sample_rate: rate,
                                });
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                            if !done.load(Ordering::Acquire) =>
                        {
                            continue
                        }
                        Err(_) => break,
                    }
                }
                seen
            })
            .map_err(|e| e.to_string())?;
        *slot = Some(Recording {
            recorder,
            file,
            _dir: dir,
            rms,
            closing,
            bridge: Some(bridge),
        });
        Ok(())
    }

    pub fn cancel(&self) {
        if let Some(active) = self.active.lock().take() {
            let _ = active.recorder.stop();
        } else {
            let _ = self.inner.stop();
        }
        self.set_live_tap(None);
    }

    pub fn finish(&self) -> Result<(CaptureResult, usize), String> {
        let active = self.active.lock().take();
        let Some(mut active) = active else {
            let result = self.inner.stop().map_err(|e| e.to_string())?;
            let count = result.samples.len();
            return Ok((result, count));
        };
        let summary = active.recorder.stop().map_err(|e| e.to_string())?;
        active.closing.store(true, Ordering::Release);
        let count = (summary.duration_seconds * f64::from(summary.sample_rate)).round() as usize;
        self.set_live_tap(None);
        if let Some(bridge) = active.bridge.take() {
            let observed = bridge.join().map_err(|_| "audio delivery interrupted")?;
            if count < observed {
                return Err("录音文件缺失部分音频，请检查磁盘剩余空间".into());
            }
        }
        decode(&active.file, summary.sample_rate, count)
            .map(|samples| {
                (
                    CaptureResult {
                        samples,
                        sample_rate: 16_000,
                    },
                    count,
                )
            })
            .map_err(|e| e.to_string())
    }
}

// The recorder emits a fixed mono PCM16 header. Read one native second at
// a time, carrying the next sample for interpolation at chunk boundaries.
fn decode(file: &File, rate: u32, count: usize) -> io::Result<Vec<f32>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "incomplete dictation recording");
    let mut reader = BufReader::new(file);
    let mut header = [0u8; 44];
    reader.read_exact(&mut header)?;
    if !(8000..=384000).contains(&rate)
        || &header[..4] != b"RIFF"
        || &header[8..12] != b"WAVE"
        || header[20..24] != [1, 0, 1, 0]
        || header[24..28] != rate.to_le_bytes()
        || header[34..36] != [16, 0]
        || &header[36..40] != b"data"
        || u32::from_le_bytes(header[40..44].try_into().unwrap()) as u64 != count as u64 * 2
        || file.metadata()?.len() != 44 + count as u64 * 2
    {
        return Err(invalid());
    }
    let mut bytes = vec![0; rate as usize * 2];
    let mut out = Vec::with_capacity(count * 16000 / rate as usize);
    let mut previous = None;
    let mut consumed = 0usize;
    while consumed < count {
        let n = (count - consumed).min(rate as usize);
        reader.read_exact(&mut bytes[..n * 2])?;
        let mut mono: Vec<f32> = bytes[..n * 2]
            .chunks_exact(2)
            .map(|v| i16::from_le_bytes([v[0], v[1]]) as f32 / 32768.)
            .collect();
        if let Some(mut block) = previous.take() {
            append_block(&mut out, &mut block, rate, Some(mono[0]));
        }
        consumed += n;
        if consumed == count {
            append_block(&mut out, &mut mono, rate, None);
        } else {
            previous = Some(mono);
        }
    }
    Ok(out)
}

fn append_block(out: &mut Vec<f32>, block: &mut Vec<f32>, rate: u32, next: Option<f32>) {
    if let Some(sample) = next {
        block.push(sample);
    }
    let converted = lumen_asr::prepare_for_asr(block, rate);
    out.extend(converted.into_iter().take(16000));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disk_audio_keeps_boundaries_and_rejects_short_files() {
        for rate in [8000, 16000, 44100, 48000] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("input.wav");
            let mut sink = lumen_asr::WavSink::create(&path, rate).unwrap();
            let n = rate as usize * 2 + 317;
            let input: Vec<_> = (0..n).map(|i| (i as f32 * 0.031).sin() * 0.5).collect();
            sink.write_samples(&input).unwrap();
            sink.finalize().unwrap();
            let actual = decode(&File::open(&path).unwrap(), rate, n).unwrap();
            let reference = lumen_asr::prepare_for_asr(&input, rate);
            assert_eq!(actual.len(), reference.len());
            assert!(actual
                .iter()
                .zip(reference)
                .all(|(a, b)| (a - b).abs() < 0.0001));
            assert!(decode(&File::open(&path).unwrap(), rate, n + 1).is_err());
        }
    }
}
