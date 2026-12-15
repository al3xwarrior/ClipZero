//! Command-line recorder for testing and benchmarking the recording pipeline.
//!
//! Runs a full session (capture, hardware encode, audio, replay buffer) on the
//! primary monitor, then saves the buffer the same way the hotkey does.

use std::{path::PathBuf, sync::Arc, time::Duration};

use clipzero::{
    capture::Target,
    mux,
    session::{Session, SessionConfig, SessionEvent},
};
use windows::Win32::{
    Foundation::POINT,
    Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint},
    Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFStartup},
    System::Com::{COINIT_MULTITHREADED, CoInitializeEx},
    UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
};

const USAGE: &str = "usage: clipzero-record [--seconds N] [--fps N] [--bitrate-mbps N] [--height N] [--mic] [--no-audio] [--volume PERCENT] [--mic-volume PERCENT] [--encoder NAME] [--codec h264|hevc|av1] [--game-pid PID] [--out FILE]";

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (mut seconds, mut out) = (10u32, PathBuf::from("clip.mp4"));
    let mut cfg = SessionConfig {
        target: Target::Monitor(0),
        fps: 60,
        bitrate: 20_000_000,
        height: None,
        replay_seconds: 0,
        system_audio: true,
        microphone: false,
        system_device: None,
        microphone_device: None,
        system_volume: 100,
        microphone_volume: 100,
        game_pid: None,
        encoder: "auto".into(),
        codec: Default::default(),
        stats_interval: Duration::from_secs(1),
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or(USAGE);
        match flag.as_str() {
            "--seconds" => seconds = value()?.parse()?,
            "--fps" => cfg.fps = value()?.parse()?,
            "--bitrate-mbps" => cfg.bitrate = value()?.parse::<u32>()? * 1_000_000,
            "--height" => cfg.height = Some(value()?.parse()?),
            "--encoder" => cfg.encoder = value()?,
            "--game-pid" => cfg.game_pid = Some(value()?.parse()?),
            "--codec" => cfg.codec = serde_json::from_value(serde_json::Value::String(value()?)).map_err(|_| USAGE)?,
            "--out" => out = value()?.into(),
            "--volume" => cfg.system_volume = value()?.parse()?,
            "--mic-volume" => cfg.microphone_volume = value()?.parse()?,
            "--mic" => cfg.microphone = true,
            "--no-audio" => cfg.system_audio = false,
            _ => return Err(USAGE.into()),
        }
    }
    if !(1..=240).contains(&cfg.fps) || seconds == 0 || cfg.bitrate == 0 {
        return Err("fps must be 1-240; seconds and bitrate must be > 0".into());
    }
    cfg.replay_seconds = seconds;

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        cfg.target = Target::Monitor(MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY).0 as isize);
    }

    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let session = Session::start(
        cfg,
        Arc::new(move |e| {
            let line = match e {
                SessionEvent::Started { encoder, width, height } => format!("encoder  {encoder} -> {width}x{height}"),
                SessionEvent::Stats(s) => format!("stats    {s}"),
                SessionEvent::Warning(w) => format!("warning  {w}"),
                SessionEvent::Notice(t, n) => format!("notice   {t}: {n}"),
                SessionEvent::CaptureClosed => "capture closed".into(),
                SessionEvent::Failed(f) => {
                    let _ = tx.send(f.clone());
                    format!("FAILED   {f}")
                }
            };
            println!("{line}");
        }),
    );
    // Record for the buffer length plus a little, so the ring has filled and evicted.
    if let Ok(err) = rx.recv_timeout(Duration::from_millis(seconds as u64 * 1000 + 1500)) {
        session.stop();
        return Err(err.into());
    }
    let clip = session.clip().ok_or("nothing was recorded")?;
    session.stop();
    let secs = mux::write_mp4(&out, &clip)?;
    println!(
        "saved    {} ({secs:.2} s, {} video frames, {} audio tracks, {:.1} MB)",
        out.display(),
        clip.video.len(),
        clip.audio.len(),
        std::fs::metadata(&out)?.len() as f64 / 1048576.0
    );
    Ok(())
}
