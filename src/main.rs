//! ClipZero — milestone 2: hardware-accelerated recording proof of concept.
//!
//! `clipzero record` captures the primary monitor for a fixed duration with
//! WGC, encodes it on the GPU, and writes an MP4, printing diagnostics each second.

mod capture;
mod diag;
mod encoder;
mod mux;

use std::{
    path::PathBuf,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use windows::Win32::{
    Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFShutdown, MFStartup},
    System::Com::{COINIT_MULTITHREADED, CoInitializeEx},
};

use capture::{Gpu, MonitorCapture};
use encoder::{EncoderConfig, HwEncoder};

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

struct Args {
    seconds: u64,
    fps: u32,
    bitrate_mbps: u32,
    height: Option<u32>,
    out: PathBuf,
}

const USAGE: &str = "usage: clipzero record [--seconds N] [--fps N] [--bitrate-mbps N] [--height N] [--out FILE]";

fn parse_args() -> BoxResult<Args> {
    let mut it = std::env::args().skip(1);
    if it.next().as_deref() != Some("record") {
        return Err(USAGE.into());
    }
    let mut a = Args { seconds: 10, fps: 60, bitrate_mbps: 20, height: None, out: "clip.mp4".into() };
    while let Some(flag) = it.next() {
        let v = it.next().ok_or(USAGE)?;
        match flag.as_str() {
            "--seconds" => a.seconds = v.parse()?,
            "--fps" => a.fps = v.parse()?,
            "--bitrate-mbps" => a.bitrate_mbps = v.parse()?,
            "--height" => a.height = Some(v.parse()?),
            "--out" => a.out = v.into(),
            _ => return Err(USAGE.into()),
        }
    }
    if !(1..=240).contains(&a.fps) || a.seconds == 0 || a.bitrate_mbps == 0 {
        return Err("fps must be 1-240; seconds and bitrate must be > 0".into());
    }
    Ok(a)
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run() -> BoxResult<()> {
    let args = parse_args()?;
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
    }
    let result = record(&args);
    unsafe { MFShutdown()? };
    result
}

fn wait_until(what: &str, mut ok: impl FnMut() -> BoxResult<bool>) -> BoxResult<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ok()? {
        if Instant::now() > deadline {
            return Err(format!("timed out waiting for {what}").into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn record(args: &Args) -> BoxResult<()> {
    let even = |v: u32| v & !1;
    let mut monitor = diag::ProcessMonitor::new();
    let ram_before = monitor.sample().private_mb;
    let gpu = Gpu::new()?;
    let cap = MonitorCapture::start(&gpu, args.fps)?;
    let (width, height) = match args.height {
        Some(h) => (even((cap.width as u64 * h as u64 / cap.height as u64) as u32), even(h)),
        None => (even(cap.width), even(cap.height)),
    };
    let cfg = EncoderConfig { width, height, fps: args.fps, bitrate: args.bitrate_mbps * 1_000_000 };
    let mut enc = HwEncoder::new(&gpu, &cap.latest, cap.width, cap.height, cfg)?;
    println!("capture  {}x{} (primary monitor, WGC)", cap.width, cap.height);
    println!("encoder  {} -> {width}x{height} @ {} fps, {} Mbps CBR", enc.name, args.fps, args.bitrate_mbps);
    println!("memory   {ram_before:.1} MB private before init, {:.1} MB after capture+encoder init", monitor.sample().private_mb);

    let mut packets = Vec::with_capacity((args.seconds * args.fps as u64) as usize);
    wait_until("first captured frame", || Ok(cap.frames_captured.load(Ordering::Relaxed) > 0))?;
    wait_until("encoder input request", || {
        enc.poll(&mut packets)?;
        Ok(enc.ready())
    })?;

    monitor.sample();
    let fps = args.fps as u64;
    let total = args.seconds * fps;
    let (mut encoded, mut dropped, mut n) = (0u64, 0u64, 0u64);
    let mut worst_cpu: f64 = 0.0;
    let start = Instant::now();
    while n < total {
        let deadline = start + Duration::from_nanos(n * 1_000_000_000 / fps);
        if let Some(wait) = deadline.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        enc.poll(&mut packets)?;
        // If this thread fell more than a frame behind, skip the missed ticks.
        let due = (start.elapsed().as_nanos() * fps as u128 / 1_000_000_000) as u64;
        if due > n + 1 {
            let skip = (due - n - 1).min(total - n - 1);
            dropped += skip;
            n += skip;
        }
        let pts = (n * 10_000_000 / fps) as i64;
        let duration = ((n + 1) * 10_000_000 / fps) as i64 - pts;
        if enc.encode(pts, duration)? {
            encoded += 1;
        } else {
            dropped += 1;
        }
        n += 1;
        if n % fps == 0 {
            let s = monitor.sample();
            worst_cpu = worst_cpu.max(s.cpu_percent);
            let bytes: usize = packets.iter().map(|p| p.data.len()).sum();
            println!(
                "[{:>3}s] encoded {encoded:>6}  dropped {dropped:>4}  captured {:>6}  cpu {:>5.2}%  ram {:>6.1} MB (private {:>6.1})  bitstream {:>6.1} MB",
                n / fps,
                cap.frames_captured.load(Ordering::Relaxed),
                s.cpu_percent,
                s.working_set_mb,
                s.private_mb,
                bytes as f64 / 1048576.0,
            );
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    enc.finish(&mut packets)?;
    let written = mux::write_mp4(&args.out, width, height, args.fps, enc.sequence_header.as_deref(), &packets)?;
    println!(
        "done     {written} frames -> {} ({:.1} MB) | encoded {encoded}, dropped {dropped} ({:.2}%), {:.2} fps effective, peak cpu {worst_cpu:.2}%",
        args.out.display(),
        std::fs::metadata(&args.out)?.len() as f64 / 1048576.0,
        dropped as f64 * 100.0 / total as f64,
        encoded as f64 / elapsed,
    );
    Ok(())
}
