//! Clip library: an index of the clips folder, cached in SQLite
//! (`%APPDATA%\ClipZero\library.db`).
//!
//! The folder is the source of truth: [`Index::sync`] rescans it, reading MP4
//! headers only for files that are new or changed since the last scan. All
//! work runs on one worker thread ([`Library`]) that lives while the main
//! window is open.

use std::{
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, Sender, channel},
    time::UNIX_EPOCH,
};

use rusqlite::{Connection, params};
use windows::{
    Win32::{
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
        UI::Shell::{FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW, SHFileOperationW},
    },
    core::PCWSTR,
};

#[derive(Clone, Debug, PartialEq)]
pub struct ClipInfo {
    pub path: PathBuf,
    /// The game folder the clip is in ("" for clips directly in the clips folder).
    pub game: String,
    /// Creation time, seconds since the Unix epoch.
    pub created: i64,
    pub size: u64,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
}

pub struct Index {
    db: Connection,
}

type Error = Box<dyn std::error::Error + Send + Sync>;

impl Index {
    pub fn open(path: &Path) -> Result<Self, Error> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let db = Connection::open(path)?;
        // The index is only a cache of the folder: on a format change it is rebuilt.
        // Version 1: durations from the video track (version 0 read the movie header, short in early clips).
        if db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? < 1 {
            db.execute_batch("DROP TABLE IF EXISTS clips; PRAGMA user_version = 1;")?;
        }
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS clips (
                path TEXT PRIMARY KEY, game TEXT NOT NULL, created INTEGER NOT NULL,
                modified INTEGER NOT NULL, size INTEGER NOT NULL,
                duration REAL NOT NULL, width INTEGER NOT NULL, height INTEGER NOT NULL)",
        )?;
        Ok(Self { db })
    }

    /// Rescans `dir` (and its game subfolders), updates the index and returns all clips, newest first.
    pub fn sync(&mut self, dir: &Path) -> Result<Vec<ClipInfo>, Error> {
        let mut known: std::collections::HashMap<String, (i64, u64)> = std::collections::HashMap::new();
        {
            let mut q = self.db.prepare("SELECT path, modified, size FROM clips")?;
            for row in q.query_map([], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get::<_, i64>(2)? as u64))))? {
                let (p, v) = row?;
                known.insert(p, v);
            }
        }
        let tx = self.db.transaction()?;
        for file in find_clips(dir) {
            let key = file.path.to_string_lossy().into_owned();
            if known.remove(&key) == Some((file.modified, file.size)) {
                continue;
            }
            // Unreadable files (still being written by another app, damaged) are skipped until they change.
            let Some((duration, width, height)) = probe(&file.path) else { continue };
            let game = if file.path.parent() == Some(dir) { String::new() } else { file.path.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() };
            tx.execute(
                "INSERT OR REPLACE INTO clips VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![key, game, file.created, file.modified, file.size as i64, duration, width, height],
            )?;
        }
        // Whatever was not found on disk is gone (deleted, moved, or another clips folder).
        for gone in known.keys() {
            tx.execute("DELETE FROM clips WHERE path = ?1", [gone])?;
        }
        tx.commit()?;
        let mut q = self.db.prepare("SELECT path, game, created, size, duration, width, height FROM clips ORDER BY created DESC")?;
        let rows = q.query_map([], |r| {
            Ok(ClipInfo {
                path: PathBuf::from(r.get::<_, String>(0)?),
                game: r.get(1)?,
                created: r.get(2)?,
                size: r.get::<_, i64>(3)? as u64,
                duration: r.get(4)?,
                width: r.get(5)?,
                height: r.get(6)?,
            })
        })?;
        // Only clips inside the current folder (the index may still hold another folder's clips).
        Ok(rows.filter_map(Result::ok).filter(|c| c.path.starts_with(dir)).collect())
    }
}

struct FoundFile {
    path: PathBuf,
    created: i64,
    modified: i64,
    size: u64,
}

/// `.mp4` files in `dir` and one level of subfolders (ClipZero saves to `<dir>\<Game>\`).
fn find_clips(dir: &Path) -> Vec<FoundFile> {
    let mut out = Vec::new();
    let mut dirs = vec![(dir.to_path_buf(), 0)];
    while let Some((d, depth)) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let Ok(meta) = e.metadata() else { continue };
            let path = e.path();
            if meta.is_dir() {
                if depth == 0 {
                    dirs.push((path, 1));
                }
            } else if path.extension().is_some_and(|x| x.eq_ignore_ascii_case("mp4")) {
                let secs = |t: std::io::Result<std::time::SystemTime>| t.ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
                let modified = secs(meta.modified());
                let created = secs(meta.created()).min(modified.max(1));
                out.push(FoundFile { path, created, modified, size: meta.len() });
            }
        }
    }
    out
}

/// Duration and video size from the MP4 header (no decoding). The video track's own duration is
/// used: clips from before the muxer fix have a movie header a few percent short.
fn probe(path: &Path) -> Option<(f64, u32, u32)> {
    let file = File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let mp4 = mp4::Mp4Reader::read_header(BufReader::new(file), size).ok()?;
    let video = mp4.tracks().values().find(|t| t.track_type().ok() == Some(mp4::TrackType::Video))?;
    Some((video.duration().as_secs_f64(), video.width() as u32, video.height() as u32))
}

/// Renames a clip within its folder. `name` is the new file name without extension.
pub fn rename(path: &Path, name: &str) -> Result<PathBuf, String> {
    let name: String = name.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    let name = name.trim().trim_end_matches('.');
    if name.is_empty() {
        return Err("The name cannot be empty.".into());
    }
    let new = path.with_file_name(format!("{name}.mp4"));
    if new == path {
        return Ok(new);
    }
    // Case-only renames are the same file on Windows; anything else must not overwrite.
    if new.exists() && !new.to_string_lossy().eq_ignore_ascii_case(&path.to_string_lossy()) {
        return Err(format!("\"{name}\" already exists."));
    }
    std::fs::rename(path, &new).map_err(|e| e.to_string())?;
    Ok(new)
}

/// Moves a file to the Recycle Bin (it can be restored from there).
pub fn recycle(path: &Path) -> Result<(), String> {
    let from: Vec<u16> = path.as_os_str().encode_wide_vec().into_iter().chain([0, 0]).collect();
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    match unsafe { SHFileOperationW(&mut op) } {
        0 if !op.fAnyOperationsAborted.as_bool() => Ok(()),
        code => Err(format!("Could not move it to the Recycle Bin (error {code}).")),
    }
}

trait EncodeWide {
    fn encode_wide_vec(&self) -> Vec<u16>;
}
impl EncodeWide for std::ffi::OsStr {
    fn encode_wide_vec(&self) -> Vec<u16> {
        std::os::windows::ffi::OsStrExt::encode_wide(self).collect()
    }
}

pub enum Command {
    Sync(PathBuf),
    Rename(PathBuf, String),
    Delete(PathBuf),
}

pub enum Update {
    Clips(Vec<ClipInfo>),
    Error(String),
}

/// The library worker thread. Dropping it ends the thread.
pub struct Library {
    tx: Sender<Command>,
}

impl Library {
    pub fn spawn(db: PathBuf, on_update: impl Fn(Update) + Send + 'static) -> Self {
        let (tx, rx) = channel();
        std::thread::Builder::new()
            .name("library".into())
            .spawn(move || worker(db, rx, on_update))
            .expect("spawn library thread");
        Self { tx }
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.tx.send(cmd);
    }
}

fn worker(db: PathBuf, rx: Receiver<Command>, on_update: impl Fn(Update)) {
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let mut index = match Index::open(&db) {
        Ok(i) => i,
        Err(e) => return on_update(Update::Error(format!("Clip library unavailable: {e}"))),
    };
    let mut dir = PathBuf::new();
    while let Ok(first) = rx.recv() {
        // Handle everything queued, then rescan once.
        for cmd in std::iter::once(first).chain(std::iter::from_fn(|| rx.try_recv().ok())) {
            let error = match cmd {
                Command::Sync(d) => {
                    dir = d;
                    None
                }
                Command::Rename(path, name) => rename(&path, &name).err(),
                Command::Delete(path) => recycle(&path).err(),
            };
            if let Some(e) = error {
                on_update(Update::Error(e));
            }
        }
        match index.sync(&dir) {
            Ok(clips) => on_update(Update::Clips(clips)),
            Err(e) => on_update(Update::Error(format!("Could not read the clips folder: {e}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mux::{Clip, Packet, write_mp4};

    fn tiny_clip(path: &Path) {
        // SPS/PPS for a 64x64 stream; the content does not need to decode for indexing.
        let sps = [0x67, 0x42, 0xc0, 0x0a, 0xd9, 0x07, 0x3c, 0x04, 0x40, 0x00, 0x00, 0x03, 0x00, 0x40, 0x00, 0x00, 0x0f, 0x03, 0xc4, 0x89, 0x92];
        let mut header = vec![0, 0, 0, 1];
        header.extend_from_slice(&sps);
        header.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xcb, 0x83, 0xcb, 0x20]);
        let video = (0..60).map(|i| Packet { pts: i * 10_000_000 / 30, keyframe: i % 30 == 0, data: vec![0, 0, 0, 1, 0x65, 0x88].into() }).collect();
        let clip = Clip { width: 64, height: 64, fps: 30, sequence_header: Some(header), video, audio: vec![] };
        write_mp4(path, &clip).unwrap();
    }

    #[test]
    fn indexes_renames_and_forgets_clips() {
        let root = std::env::temp_dir().join(format!("clipzero_library_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let clips = root.join("clips");
        std::fs::create_dir_all(clips.join("Test Game")).unwrap();
        tiny_clip(&clips.join("Test Game").join("a.mp4"));
        tiny_clip(&clips.join("loose.mp4"));
        std::fs::write(clips.join("Test Game").join("broken.mp4"), b"not an mp4").unwrap();
        std::fs::write(clips.join("notes.txt"), b"x").unwrap();

        let mut index = Index::open(&root.join("library.db")).unwrap();
        let list = index.sync(&clips).unwrap();
        assert_eq!(list.len(), 2, "broken and non-mp4 files are skipped");
        let a = list.iter().find(|c| c.game == "Test Game").unwrap();
        assert_eq!((a.width, a.height), (64, 64));
        assert!((a.duration - 2.0).abs() < 0.1, "duration {}", a.duration);
        assert!(list.iter().any(|c| c.game.is_empty()));

        let renamed = rename(&a.path, "  my: clip  ").unwrap();
        assert_eq!(renamed.file_name().unwrap(), "my_ clip.mp4");
        assert!(rename(&renamed, "   ").is_err());
        std::fs::remove_file(clips.join("loose.mp4")).unwrap();
        let list = index.sync(&clips).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].path, renamed);

        // Another folder shows none of these clips.
        assert!(index.sync(&root.join("elsewhere")).unwrap().is_empty());
        drop(index);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
