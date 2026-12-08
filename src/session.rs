//! A recording session: capture + hardware encode + audio into a replay buffer.
//!
//! Threads: one video thread (capture setup, GPU conversion, encoder, frame
//! pacing) and one thread per audio source. All of them write into a shared,
//! bounded [`Replay`]. Nothing blocks the caller: start-up results, failures and
//! diagnostics are reported through the [`EventSink`].
//!
//! Locking: `Capture::latest` and the `Replay` mutex are never held at the same
//! time. While `latest` is held, only D3D11 calls are made (those take D3D's
//! internal multithread lock), so the order is always latest → D3D, never the reverse.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use windows::Win32::System::{
    Com::{COINIT_MULTITHREADED, CoInitializeEx},
    Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
};

use crate::{
    audio,
    capture::{Capture, Gpu, Target, read_back},
    diag::ProcessMonitor,
    encoder::{EncoderConfig, HwEncoder},
    mux::{Clip, Codec},
    replay::Replay,
};

/// QPC time in 100 ns units, the clock WASAPI uses for its timestamps.
pub fn now_100ns() -> i64 {
    let (mut count, mut freq) = (0i64, 1i64);
    unsafe {
        let _ = QueryPerformanceCounter(&mut count);
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    (count as i128 * 10_000_000 / freq as i128) as i64
}

#[derive(Clone, Debug)]
pub struct SessionConfig {
    pub target: Target,
    pub fps: u32,
    pub bitrate: u32,
    /// Output height; width follows the monitor's aspect ratio. None = native.
    pub height: Option<u32>,
    pub replay_seconds: u32,
    pub system_audio: bool,
    pub microphone: bool,
    /// Endpoint ids; None follows the Windows default device.
    pub system_device: Option<String>,
    pub microphone_device: Option<String>,
    /// Record only this process's sounds on the game audio track (falls back to the device).
    pub game_pid: Option<u32>,
    pub encoder: String,
    pub codec: Codec,
    /// How often a diagnostics line is emitted.
    pub stats_interval: Duration,
}

#[derive(Debug)]
pub enum SessionEvent {
    Started { encoder: String, width: u32, height: u32 },
    Stats(String),
    Warning(String),
    /// A problem the user should hear about: (title, text).
    Notice(String, String),
    /// The video pipeline stopped; the session is dead.
    Failed(String),
    /// The captured window/monitor went away.
    CaptureClosed,
}

pub type EventSink = Arc<dyn Fn(SessionEvent) + Send + Sync>;

/// A captured frame as (width, height, BGRA rows), or why there is none.
pub type Screenshot = Result<(u32, u32, Vec<u8>), String>;
type ShotRequest = Arc<Mutex<Option<mpsc::Sender<Screenshot>>>>;

pub struct Session {
    replay: Arc<Mutex<Replay>>,
    stop: Arc<AtomicBool>,
    shot: ShotRequest,
    threads: Vec<JoinHandle<()>>,
}

impl Session {
    pub fn start(cfg: SessionConfig, events: EventSink) -> Self {
        let (t0, start) = (now_100ns(), Instant::now());
        let sources: Vec<(audio::Source, Option<String>)> = [
            (cfg.system_audio, cfg.game_pid.map_or(audio::Source::System, audio::Source::Game), cfg.system_device.clone()),
            (cfg.microphone, audio::Source::Microphone, cfg.microphone_device.clone()),
        ]
        .into_iter()
        .filter(|(on, ..)| *on)
        .map(|(_, s, d)| (s, d))
        .collect();
        let replay = Arc::new(Mutex::new(Replay::new(cfg.replay_seconds, sources.len())));
        let stop = Arc::new(AtomicBool::new(false));

        let mut threads = Vec::new();
        for (track, (source, device)) in sources.into_iter().enumerate() {
            threads.push(audio::spawn(source, device, track, t0, replay.clone(), stop.clone(), events.clone()));
        }
        let shot = ShotRequest::default();
        let (r, s, sh) = (replay.clone(), stop.clone(), shot.clone());
        threads.push(
            std::thread::Builder::new()
                .name("video".into())
                .spawn(move || {
                    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                    if let Err(e) = video_thread(&cfg, start, &r, &s, &sh, &events) {
                        events(SessionEvent::Failed(e.to_string()));
                    }
                })
                .expect("spawn video thread"),
        );
        Self { replay, stop, shot, threads }
    }

    /// Asks the video thread for the latest captured frame (at capture size, not scaled).
    pub fn screenshot(&self) -> mpsc::Receiver<Screenshot> {
        let (tx, rx) = mpsc::channel();
        *self.shot.lock().unwrap() = Some(tx);
        rx
    }

    /// Snapshot of the replay buffer; None until the first keyframe is encoded.
    pub fn clip(&self) -> Option<Clip> {
        self.replay.lock().unwrap().clip()
    }

    /// Stops all threads and waits for them.
    pub fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads {
            let _ = t.join();
        }
    }
}

fn even(v: u32) -> u32 {
    (v & !1).max(2)
}

fn video_thread(cfg: &SessionConfig, start: Instant, replay: &Mutex<Replay>, stop: &AtomicBool, shot: &ShotRequest, events: &EventSink) -> windows::core::Result<()> {
    let mut monitor = ProcessMonitor::new();
    let gpu = Gpu::new()?;
    let capture = Capture::start(&gpu, cfg.target, cfg.fps)?;
    // Record at the monitor's resolution (optionally scaled) so a game switching
    // between windowed and fullscreen keeps a stable output size.
    let (mw, mh) = cfg.target.monitor_size();
    let (width, height) = match cfg.height {
        Some(h) if h < mh => (even((mw as u64 * h as u64 / mh as u64) as u32), even(h)),
        _ => (even(mw), even(mh)),
    };
    let mut ecfg = EncoderConfig { width, height, fps: cfg.fps, bitrate: cfg.codec.bitrate(cfg.bitrate), preferred: cfg.encoder.clone(), codec: cfg.codec };
    let mut enc = match HwEncoder::new(&gpu, ecfg.clone()) {
        // HEVC/AV1 chosen on another PC, or the GPU refuses this size: record H.264 instead.
        Err(e) if cfg.codec != Codec::H264 => {
            events(SessionEvent::Warning(format!("{} encoder unavailable ({}); recording H.264", cfg.codec.label(), e.message())));
            (ecfg.codec, ecfg.bitrate) = (Codec::H264, cfg.bitrate);
            HwEncoder::new(&gpu, ecfg.clone())?
        }
        r => r?,
    };
    {
        let mut r = replay.lock().unwrap();
        (r.width, r.height, r.fps, r.codec) = (width, height, cfg.fps, ecfg.codec);
    }
    events(SessionEvent::Started { encoder: enc.name.clone(), width, height });

    let fps = cfg.fps as u64;
    let tick = |n: u64| Duration::from_nanos(n * 1_000_000_000 / fps);
    // Ticks are counted from session start (t0), shared with audio. Skip the ones spent initialising.
    let mut n = (start.elapsed().as_nanos() * fps as u128 / 1_000_000_000) as u64 + 1;
    let (mut encoded, mut dropped, mut repeated, mut closed_reported) = (0u64, 0u64, 0u64, false);
    // A tick with no new captured frame (static screen, menus, a game below the target fps) is
    // not encoded again: the previous frame lasts longer instead, since the MP4's durations come
    // from timestamps. A few frames a second still go out so a saved clip ends close to "now".
    let max_repeats = (fps / 10).max(1) as u32 - 1;
    let (mut last_captured, mut repeats) = (0u64, 0u32);
    let mut packets = Vec::new();
    let mut next_stats = Instant::now() + cfg.stats_interval;
    while !stop.load(Ordering::Relaxed) {
        if let Some(wait) = (start + tick(n)).checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        enc.poll(&mut packets)?;
        if !packets.is_empty() {
            let mut r = replay.lock().unwrap();
            if r.sequence_header.is_none() {
                r.sequence_header = enc.sequence_header.clone();
            }
            for p in packets.drain(..) {
                r.push_video(p);
            }
        }
        // If this thread fell more than a frame behind, skip the missed ticks.
        let due = (start.elapsed().as_nanos() * fps as u128 / 1_000_000_000) as u64;
        if due > n + 1 {
            dropped += due - n - 1;
            n = due;
        }
        // Nothing to encode until the first frame arrives (e.g. the window starts minimised).
        let captured = capture.frames_captured.load(Ordering::Relaxed);
        if captured == last_captured && captured > 0 && repeats < max_repeats {
            repeats += 1;
            repeated += 1;
        } else if captured > 0 {
            let pts = (n * 10_000_000 / fps) as i64;
            let duration = ((n + 1) * 10_000_000 / fps) as i64 - pts;
            if enc.encode(&capture.latest, pts, duration)? {
                encoded += 1;
                (last_captured, repeats) = (captured, 0);
            } else {
                dropped += 1;
            }
        }
        n += 1;

        let request = shot.lock().unwrap().take();
        if let Some(tx) = request {
            let frame = if captured == 0 { Err("Nothing has been captured yet.".into()) } else { read_back(&gpu, &capture.latest).map_err(|e| e.message().to_string()) };
            let _ = tx.send(frame);
        }
        if capture.closed.load(Ordering::Relaxed) && !closed_reported {
            closed_reported = true;
            events(SessionEvent::CaptureClosed);
        }
        if Instant::now() >= next_stats {
            next_stats += cfg.stats_interval;
            let s = monitor.sample();
            let (bytes, secs) = {
                let r = replay.lock().unwrap();
                (r.bytes(), r.seconds())
            };
            events(SessionEvent::Stats(format!(
                "encoded {encoded} dropped {dropped} ({:.2}%) repeated {repeated} captured {} | cpu {:.2}% ram {:.1} MB private {:.1} MB | buffer {:.1} s {:.1} MB",
                dropped as f64 * 100.0 / (encoded + dropped).max(1) as f64,
                capture.frames_captured.load(Ordering::Relaxed),
                s.cpu_percent,
                s.working_set_mb,
                s.private_mb,
                secs,
                bytes as f64 / 1048576.0,
            )));
        }
    }
    Ok(())
}
