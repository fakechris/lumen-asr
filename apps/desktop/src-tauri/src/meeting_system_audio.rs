//! Dual-track glue: Core Audio system-audio tap → second meeting WAV track.
//!
//! Bridges the platform capture ([`lumen_platform_macos::SystemAudioCapture`],
//! macOS 14.2+ process tap, capability-gated) to the recorder's second track
//! ([`lumen_asr::SystemTrackRecorder`], the same streaming WAV machinery as
//! the mic path). Everything here is **best-effort**: any failure to start,
//! feed, or finalize the system track degrades the meeting to mic-only with a
//! warning — it must never fail or interrupt the microphone recording.
//!
//! Cross-platform by construction: on non-macOS (and on macOS without the
//! capability) `SystemAudioCapture::start` reports `Unsupported`, so
//! [`MeetingSystemAudio::start`] returns `None` and the recording is exactly
//! the pre-dual-track mic-only path.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use lumen_asr::{
    LiveTapSender, MeetingAudioFormat, RecordingSummary, SystemTrackRecorder, SystemTrackSender,
};
use lumen_platform_macos::{
    SystemAudioCapture, SystemAudioError, SystemAudioSink, SystemAudioTarget,
};

/// One live tap→WAV session for the active meeting recording.
struct Session {
    capture: SystemAudioCapture,
    pulse: crate::meeting_input::Pulse,
    target: SystemAudioTarget,
    sink: SystemAudioSink,
    slot: Arc<Mutex<Option<SystemTrackSender>>>,
    rate: u32,
    track: SystemTrackRecorder,
}

/// App-state holder for the (at most one) system-audio track session.
#[derive(Default)]
pub struct MeetingSystemAudio {
    inner: Mutex<Option<Session>>,
}

impl MeetingSystemAudio {
    /// Whether this host can capture system audio at all (macOS 14.2+ with the
    /// process-tap API present). Cheap runtime probe, no side effects.
    pub fn capability_available() -> bool {
        lumen_platform_macos::system_audio_capability_available()
    }

    /// Try to start the system-audio track into `out_path`. Returns the tap
    /// sample rate on success, or `None` when unavailable/failed — the caller
    /// records mic-only in that case (a warning is logged here).
    ///
    /// `live` optionally fans a copy of each tap chunk out to the real-time
    /// preview worker (bounded, non-blocking, timestamped on the meeting's
    /// unified timeline). Only chunks the WAV writer accepted are forwarded,
    /// so the live feed respects pause/finalize exactly like the file does.
    ///
    /// The tap must be started before the WAV sink exists (the tap reports its
    /// native sample rate, which the WAV header needs), so the capture sink
    /// forwards through a late-bound slot; the handful of callbacks that can
    /// fire before the slot is filled are dropped (a few ms at session start).
    pub fn start(
        &self,
        out_path: PathBuf,
        bundle_ids: Vec<String>,
        live: Option<LiveTapSender>,
        format: MeetingAudioFormat,
    ) -> Option<u32> {
        let mut guard = match self.inner.lock() {
            Ok(guard) => guard,
            Err(_) => {
                tracing::warn!("system audio session lock poisoned; recording mic-only");
                return None;
            }
        };
        if guard.is_some() {
            tracing::warn!("system audio session already running; recording mic-only");
            return None;
        }

        let slot: Arc<Mutex<Option<SystemTrackSender>>> = Arc::new(Mutex::new(None));
        let pulse = crate::meeting_input::Pulse::default();
        let heartbeat = pulse.clone();
        let sink_slot = Arc::clone(&slot);
        let sink: SystemAudioSink = Arc::new(move |samples: &[f32]| {
            if let Ok(sender) = sink_slot.lock() {
                if let Some(sender) = sender.as_ref() {
                    // WAV first (authoritative). Its `push` returns `false`
                    // while paused/finalized, which also gates the live copy —
                    // the preview never hears audio the file did not keep.
                    if sender.push(samples) {
                        heartbeat.beat();
                        if let Some(live) = live.as_ref() {
                            heartbeat.preview(live.push(samples));
                        }
                    }
                }
            }
        });

        let target = SystemAudioTarget::new(bundle_ids);
        if target.is_empty() {
            tracing::info!("no configured system-audio target; recording mic-only");
            return None;
        }

        let mut capture = SystemAudioCapture::new();
        let mut sample_rate_opt = None;
        // The conference app may momentarily be silent or finishing output setup
        // at recording start. Give a brief grace window (up to ~600ms) before giving up.
        for attempt in 0..4 {
            match capture.start(&target, Arc::clone(&sink)) {
                Ok(rate) => {
                    sample_rate_opt = Some(rate);
                    break;
                }
                Err(SystemAudioError::NoMatchingProcesses { .. }) if attempt < 3 => {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
                Err(e) => {
                    // Capability absent, permission denied, or a HAL failure —
                    // all degrade to mic-only. This is the designed fallback, so
                    // log-and-continue rather than surfacing an error.
                    tracing::warn!(error = %e, "system audio capture unavailable; recording mic-only");
                    return None;
                }
            }
        }
        let Some(sample_rate) = sample_rate_opt else {
            tracing::warn!(
                "system audio capture target had no active audio processes; recording mic-only"
            );
            return None;
        };

        let track = match SystemTrackRecorder::create_with_format(&out_path, sample_rate, format) {
            Ok(track) => track,
            Err(e) => {
                capture.stop();
                tracing::warn!(
                    error = %e,
                    path = %out_path.display(),
                    "could not create system audio wav; recording mic-only"
                );
                return None;
            }
        };
        track.sender().push(&[0.0]);
        if let Ok(mut sender) = slot.lock() {
            *sender = Some(track.sender());
        }

        tracing::info!(
            sample_rate,
            path = %out_path.display(),
            targets = ?target.bundle_ids(),
            "system audio track recording started"
        );
        *guard = Some(Session {
            capture,
            track,
            pulse,
            target,
            sink,
            slot,
            rate: sample_rate,
        });
        Some(sample_rate)
    }

    pub fn preview_lost(&self) -> bool {
        self.inner
            .lock()
            .ok()
            .is_some_and(|g| g.as_ref().is_some_and(|s| s.pulse.preview_lost()))
    }
    pub fn stalled(&self) -> Option<bool> {
        Some(self.inner.lock().ok()?.as_ref()?.pulse.stalled())
    }

    pub fn retry(&self) -> Result<(), String> {
        let mut guard = self.inner.lock().map_err(|e| e.to_string())?;
        let session = guard.as_mut().ok_or("未开启系统音频")?;
        if !session.pulse.stalled() {
            return Ok(());
        }
        session.capture.stop();
        *session.slot.lock().map_err(|e| e.to_string())? = None;
        session.capture = SystemAudioCapture::new();
        let rate = session
            .capture
            .start(&session.target, session.sink.clone())
            .map_err(|e| e.to_string())?;
        if rate != session.rate {
            session.capture.stop();
            return Err(format!("请恢复系统音频采样率 {} Hz 后重试", session.rate));
        }
        session.pulse.beat();
        *session.slot.lock().map_err(|e| e.to_string())? = Some(session.track.sender());
        Ok(())
    }

    /// Pause/resume the system track in lockstep with the mic recorder, so
    /// paused wall-clock time is dropped from both timelines equally.
    pub fn set_paused(&self, paused: bool) {
        if let Ok(guard) = self.inner.lock() {
            if let Some(session) = guard.as_ref() {
                if paused {
                    session.pulse.flush(&session.track);
                } else {
                    session.pulse.beat();
                }
                session.track.set_paused(paused);
                if !paused {
                    session.track.sender().push(&[0.0]);
                }
            }
        }
    }

    /// Seconds since the captured system-output track last carried physical
    /// audio above the room-noise threshold. Remote speech therefore keeps an
    /// attended meeting alive even while the local microphone is quiet.
    pub fn silence_seconds(&self) -> Option<f64> {
        self.inner.lock().ok().and_then(|guard| {
            guard
                .as_ref()
                .and_then(|session| session.track.silence_seconds())
        })
    }

    /// Stop the tap and finalize the system WAV. Returns the finalized track
    /// summary, or `None` when no session was running or the finalize failed
    /// (logged) — mirroring the best-effort contract of the whole track.
    pub fn stop(&self) -> Option<RecordingSummary> {
        let session = match self.inner.lock() {
            Ok(mut guard) => guard.take()?,
            Err(_) => {
                tracing::warn!("system audio session lock poisoned on stop");
                return None;
            }
        };
        let Session {
            mut capture,
            track,
            pulse,
            ..
        } = session;
        // Stop the tap first so no callback races the writer finalize.
        capture.stop();
        pulse.flush(&track);
        match track.finalize() {
            Ok(summary) => {
                tracing::info!(
                    duration_seconds = summary.duration_seconds,
                    path = %summary.wav_path.display(),
                    "system audio track finalized"
                );
                Some(summary)
            }
            Err(e) => {
                tracing::warn!(error = %e, "system audio wav finalize failed");
                None
            }
        }
    }
}
