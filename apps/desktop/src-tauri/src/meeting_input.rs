//! The file writer lives for the entire recording. A retry only replaces its input.
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use lumen_asr::{
    LiveTapSender, MeetingAudioFormat, RecordingSummary, SystemTrackRecorder, SystemTrackSender,
};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct Pulse(Arc<Mutex<(Instant, bool)>>, Arc<AtomicBool>);
impl Default for Pulse {
    fn default() -> Self {
        Self(
            Arc::new(Mutex::new((Instant::now(), false))),
            Arc::default(),
        )
    }
}
impl Pulse {
    pub fn preview(&self, delivered: bool) {
        self.1.store(!delivered, Ordering::Relaxed);
    }
    pub fn preview_lost(&self) -> bool {
        self.1.load(Ordering::Relaxed)
    }
    pub fn beat(&self) {
        if let Ok(mut last) = self.0.lock() {
            *last = (Instant::now(), false);
        }
    }
    pub fn failed(&self) {
        if let Ok(mut last) = self.0.lock() {
            last.1 = true;
        }
    }
    pub fn stalled(&self) -> bool {
        self.0
            .lock()
            .map(|v| v.1 || v.0.elapsed() >= Duration::from_secs(2))
            .unwrap_or(true)
    }
    // Give the writer a final arrival timestamp so its normal gap detector
    // covers an outage extending to stop or pause, even with no next callback.
    pub fn flush(&self, track: &SystemTrackRecorder) {
        track.sender().push(&[0.0]);
    }
}
struct Input {
    running: Arc<AtomicBool>,
    stop: mpsc::Sender<()>,
    handle: Option<std::thread::JoinHandle<()>>,
}
impl Drop for Input {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        let _ = self.stop.send(());
        if let Some(h) = self.handle.take() {
            let deadline = Instant::now() + Duration::from_millis(250);
            while !h.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
    }
}
#[derive(Clone)]
struct Feed {
    pulse: Pulse,
    writer: SystemTrackSender,
    live: Option<LiveTapSender>,
    running: Arc<AtomicBool>,
}
fn build<T>(
    device: &cpal::Device,
    cfg: &cpal::StreamConfig,
    feed: Feed,
) -> Result<cpal::Stream, String>
where
    T: Sample + SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    let channels = cfg.channels.max(1) as usize;
    let errors = feed.clone();
    device
        .build_input_stream(
            cfg,
            move |data: &[T], _| {
                if !feed.running.load(Ordering::Acquire) || data.is_empty() {
                    return;
                }
                let mono: Vec<f32> = data
                    .chunks_exact(channels)
                    .map(|frame| {
                        frame.iter().map(|v| f32::from_sample(*v)).sum::<f32>() / channels as f32
                    })
                    .collect();
                if feed.writer.push(&mono) {
                    feed.pulse.beat();
                    if let Some(live) = &feed.live {
                        feed.pulse.preview(live.push(&mono));
                    }
                }
            },
            move |_| {
                if errors.running.load(Ordering::Acquire) {
                    errors.pulse.failed();
                }
            },
            None,
        )
        .map_err(|e| e.to_string())
}
struct Session {
    input: Option<Input>,
    track: SystemTrackRecorder,
    pulse: Pulse,
    live: Option<LiveTapSender>,
    rate: u32,
    paused: bool,
}
impl Session {
    fn connect(
        &mut self,
        device: cpal::Device,
        cfg: cpal::SupportedStreamConfig,
    ) -> Result<(), String> {
        if cfg.sample_rate().0 != self.rate {
            return Err(format!("请将输入设备采样率设为 {} Hz 后重试", self.rate));
        }
        let running = Arc::new(AtomicBool::new(true));
        let feed = Feed {
            running: running.clone(),
            pulse: self.pulse.clone(),
            writer: self.track.sender(),
            live: self.live.clone(),
        };
        let (tx, rx) = mpsc::channel();
        let (stop, done) = mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("meeting-input".into())
            .spawn(move || {
                let c = cfg.config();
                let result = match cfg.sample_format() {
                    SampleFormat::F32 => build::<f32>(&device, &c, feed),
                    SampleFormat::I16 => build::<i16>(&device, &c, feed),
                    SampleFormat::U16 => build::<u16>(&device, &c, feed),
                    _ => Err("不支持的设备格式".into()),
                }
                .and_then(|stream| {
                    stream.play().map_err(|e| e.to_string())?;
                    Ok(stream)
                });
                match result {
                    Ok(_stream) => {
                        let _ = tx.send(Ok(()));
                        let _ = done.recv();
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let input = Input {
            running,
            stop,
            handle: Some(handle),
        };
        rx.recv_timeout(Duration::from_secs(3))
            .map_err(|e| e.to_string())??;
        self.input = Some(input);
        Ok(())
    }
}
fn device_config(
    preferred: Option<String>,
) -> Result<(cpal::Device, cpal::SupportedStreamConfig), String> {
    let device = crate::volume_mon::resolve_device(&cpal::default_host(), preferred.as_deref())?;
    let cfg = device.default_input_config().map_err(|e| e.to_string())?;
    Ok((device, cfg))
}
#[derive(Default)]
pub struct MeetingInput(Mutex<Option<Session>>);
impl MeetingInput {
    pub fn start_with_options(
        &self,
        preferred: Option<String>,
        path: PathBuf,
        format: MeetingAudioFormat,
        live: Option<LiveTapSender>,
    ) -> Result<u32, String> {
        let mut guard = self.0.lock().map_err(|e| e.to_string())?;
        if guard.is_some() {
            return Err("录音中".into());
        }
        let (device, cfg) = device_config(preferred)?;
        let rate = cfg.sample_rate().0;
        let track = SystemTrackRecorder::create_with_format(&path, rate, format)
            .map_err(|e| e.to_string())?;
        track.sender().push(&[0.0]);
        let mut s = Session {
            input: None,
            track,
            pulse: Pulse::default(),
            live,
            rate,
            paused: false,
        };
        if let Err(e) = s.connect(device, cfg) {
            let _ = s.track.finalize();
            let _ = std::fs::remove_file(path);
            return Err(e);
        }
        *guard = Some(s);
        Ok(rate)
    }
    pub fn silence_seconds(&self) -> Option<f64> {
        self.0.lock().ok()?.as_ref()?.track.silence_seconds()
    }
    pub fn status(&self) -> Option<(bool, bool)> {
        let g = self.0.lock().ok()?;
        let s = g.as_ref()?;
        Some((s.paused, s.pulse.stalled()))
    }
    pub fn preview_lost(&self) -> bool {
        self.0
            .lock()
            .ok()
            .is_some_and(|g| g.as_ref().is_some_and(|s| s.pulse.preview_lost()))
    }
    pub fn retry(&self, preferred: Option<String>) -> Result<(), String> {
        let mut g = self.0.lock().map_err(|e| e.to_string())?;
        let s = g.as_mut().ok_or("未录音")?;
        if s.paused || !s.pulse.stalled() {
            return Ok(());
        }
        let (device, cfg) = device_config(preferred)?;
        if cfg.sample_rate().0 != s.rate {
            return Err(format!("请使用 {} Hz 输入设备", s.rate));
        }
        s.input.take();
        s.pulse.beat();
        if let Err(e) = s.connect(device, cfg) {
            s.pulse.failed();
            return Err(e);
        }
        Ok(())
    }
    pub fn set_paused(&self, paused: bool) -> Result<(), String> {
        let mut g = self.0.lock().map_err(|e| e.to_string())?;
        let s = g.as_mut().ok_or("未录音")?;
        if s.paused != paused {
            if paused {
                s.pulse.flush(&s.track);
            } else {
                s.pulse.beat();
            }
            s.track.set_paused(paused);
            if !paused {
                s.track.sender().push(&[0.0]);
            }
            s.paused = paused;
        }
        Ok(())
    }
    pub fn stop(&self) -> Result<RecordingSummary, String> {
        let mut s = self
            .0
            .lock()
            .map_err(|e| e.to_string())?
            .take()
            .ok_or("未录音")?;
        s.input.take();
        s.pulse.flush(&s.track);
        s.track.finalize().map_err(|e| e.to_string())
    }
}

#[test]
fn callback_loss_is_independent_of_signal_level_and_other_track() {
    let mic = Pulse::default();
    let system = Pulse::default();
    mic.0.lock().unwrap().0 -= Duration::from_secs(3);
    assert!(mic.stalled());
    assert!(!system.stalled());
    system.failed();
    assert!(system.stalled());
    mic.beat();
    assert!(!mic.stalled());
    assert!(system.stalled());
}

#[test]
fn writer_marks_missing_first_and_last_callbacks_without_stalling_peer() {
    let dir = tempfile::tempdir().unwrap();
    let open = |name: &str| SystemTrackRecorder::create(dir.path().join(name), 16000).unwrap();
    let mic = open("mic.wav");
    let system = open("system.wav");
    let pulse = Pulse::default();
    mic.sender().push(&[0.0]);
    let peer = system.sender();
    for _ in 0..18 {
        peer.push(&[0.25; 1600]);
        std::thread::sleep(Duration::from_millis(100));
    }
    pulse.flush(&mic);
    let summary = mic.finalize().unwrap();
    assert_eq!(summary.gaps.len(), 1);
    assert!(summary.gaps[0].duration_seconds > 1.5);
    let other = system.finalize().unwrap();
    assert!(other.gaps.is_empty());
    assert!((other.duration_seconds - 1.8).abs() < 0.001);
    pulse.preview(false);
    assert!(pulse.preview_lost());
    pulse.preview(true);
    assert!(!pulse.preview_lost());
}
