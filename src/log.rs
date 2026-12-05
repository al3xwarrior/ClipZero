//! Minimal append-only log file (`%APPDATA%\ClipZero\clipzero.log`), local only.

use std::{
    fs::File,
    io::Write,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use windows::Win32::System::SystemInformation::GetLocalTime;

static FILE: Mutex<Option<File>> = Mutex::new(None);
/// Developer mode (Settings › About): [`debug`] lines are written too.
static DEBUG: AtomicBool = AtomicBool::new(false);

pub fn set_debug(on: bool) {
    DEBUG.store(on, Ordering::Relaxed);
}

/// A detail line, written only in developer mode.
pub fn debug(msg: impl std::fmt::Display) {
    if DEBUG.load(Ordering::Relaxed) {
        log(format_args!("[dev] {msg}"));
    }
}

const MAX_SIZE: u64 = 1 << 20;

/// Opens the log, starting a fresh file once it grows past 1 MB.
pub fn init(path: &Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let big = std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_SIZE);
    let file = if big { File::create(path) } else { File::options().append(true).create(true).open(path) };
    *FILE.lock().unwrap() = file.ok();
}

/// Local time as "YYYY-MM-DD HH-MM-SS" (file-name safe).
pub fn timestamp() -> String {
    let t = unsafe { GetLocalTime() };
    format!("{:04}-{:02}-{:02} {:02}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

pub fn log(msg: impl std::fmt::Display) {
    let line = format!("{} {msg}\n", timestamp());
    eprint!("{line}");
    if let Some(f) = FILE.lock().unwrap().as_mut() {
        let _ = f.write_all(line.as_bytes());
    }
}
