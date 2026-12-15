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
    /// Starred: shown with the starred filter and never removed by the storage cleanup.
    pub favorite: bool,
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
                duration REAL NOT NULL, width INTEGER NOT NULL, height INTEGER NOT NULL);
            -- Not a cache: kept when the clips table is rebuilt.
            CREATE TABLE IF NOT EXISTS favorites (path TEXT PRIMARY KEY);",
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
        let mut q = self.db.prepare("SELECT c.path, game, created, size, duration, width, height, f.path IS NOT NULL FROM clips c LEFT JOIN favorites f ON f.path = c.path COLLATE NOCASE ORDER BY created DESC")?;
        let rows = q.query_map([], |r| {
            Ok(ClipInfo {
                path: PathBuf::from(r.get::<_, String>(0)?),
                game: r.get(1)?,
                created: r.get(2)?,
                size: r.get::<_, i64>(3)? as u64,
                duration: r.get(4)?,
                width: r.get(5)?,
                height: r.get(6)?,
                favorite: r.get(7)?,
            })
        })?;
        // Only clips inside the current folder (the index may still hold another folder's clips).
        Ok(rows.filter_map(Result::ok).filter(|c| c.path.starts_with(dir)).collect())
    }

    pub fn set_favorite(&mut self, paths: &[PathBuf], on: bool) -> Result<(), Error> {
        let tx = self.db.transaction()?;
        for p in paths {
            let key = p.to_string_lossy();
            if on {
                tx.execute("INSERT OR IGNORE INTO favorites VALUES (?1)", [key.as_ref()])?;
            } else {
                tx.execute("DELETE FROM favorites WHERE path = ?1 COLLATE NOCASE", [key.as_ref()])?;
            }
        }
        Ok(tx.commit()?)
    }

    /// A renamed clip stays starred.
    fn move_favorite(&self, from: &Path, to: &Path) -> Result<(), Error> {
        self.db.execute("UPDATE OR REPLACE favorites SET path = ?2 WHERE path = ?1 COLLATE NOCASE", [from.to_string_lossy(), to.to_string_lossy()])?;
        Ok(())
    }

    fn favorites(&self) -> Result<std::collections::HashSet<PathBuf>, Error> {
        let mut q = self.db.prepare("SELECT path FROM favorites")?;
        let rows = q.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.filter_map(Result::ok).map(PathBuf::from).collect())
    }
}

/// Storage cleanup: which clips go, given the folder's clips. Starred clips and the newest clip
/// are always kept; then clips older than `max_age` seconds, then the oldest until the rest
/// fit in `max_bytes`. 0 turns either rule off. Paths compare without case, as Windows does,
/// so a clips folder picked again with other capitals still finds its starred clips.
fn cleanup_plan(mut clips: Vec<FoundFile>, favorites: &std::collections::HashSet<PathBuf>, max_bytes: u64, max_age: i64, now: i64) -> Vec<PathBuf> {
    clips.sort_by_key(|c| std::cmp::Reverse(c.created));
    let mut total: u64 = clips.iter().map(|c| c.size).sum();
    let starred: std::collections::HashSet<String> = favorites.iter().map(|p| p.to_string_lossy().to_lowercase()).collect();
    let mut out = Vec::new();
    // Oldest first; index 0 (the newest) is never a candidate.
    for c in clips.iter().skip(1).rev().filter(|c| !starred.contains(&c.path.to_string_lossy().to_lowercase())) {
        let too_old = max_age > 0 && now - c.created > max_age;
        let too_big = max_bytes > 0 && total > max_bytes;
        if too_old || too_big {
            total -= c.size;
            out.push(c.path.clone());
        }
    }
    out
}

/// Moves old clips to the Recycle Bin by the storage cleanup rules (see [`cleanup_plan`]).
/// Returns the clips removed. Opens its own connection, so it can run without the window.
pub fn cleanup(db: &Path, dir: &Path, max_bytes: u64, max_age: i64) -> Result<Vec<PathBuf>, Error> {
    if max_bytes == 0 && max_age == 0 {
        return Ok(Vec::new());
    }
    // Network and removable drives often have no Recycle Bin: there "recycling" deletes for good.
    if !on_fixed_drive(dir) {
        return Err(format!("{} is not on a local fixed drive, where removed clips could not be restored; cleanup is off there", dir.display()).into());
    }
    // Without the favorites list nothing is removed: a starred clip must never go.
    let favorites = Index::open(db)?.favorites()?;
    let now = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    // Only clips ClipZero saved: the folder may hold the user's own videos too. Screenshots stay.
    let clips = find_clips(dir).into_iter().filter(|c| saved_by_clipzero(&c.path) && !is_image(&c.path)).collect();
    let mut removed = Vec::new();
    for p in cleanup_plan(clips, &favorites, max_bytes, max_age, now) {
        match recycle(&p) {
            Ok(()) => removed.push(p),
            Err(e) => crate::log::log(format!("cleanup: {}: {e}", p.display())),
        }
    }
    Ok(removed)
}

/// True for names ClipZero gives clips ("<Game> 2026-12-03 12-00-00.mp4", also trimmed copies of
/// them). A clip the user renamed counts as theirs and is never cleaned up.
fn saved_by_clipzero(path: &Path) -> bool {
    const MASK: &[u8] = b"0000-00-00 00-00-00";
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    stem.as_bytes().windows(MASK.len()).any(|w| w.iter().zip(MASK).all(|(c, m)| if *m == b'0' { c.is_ascii_digit() } else { c == m }))
}

/// True when `dir` is on a local fixed drive (which has a Recycle Bin).
fn on_fixed_drive(dir: &Path) -> bool {
    use windows::{Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumePathNameW}, core::HSTRING};
    let mut root = [0u16; 261];
    unsafe {
        GetVolumePathNameW(&HSTRING::from(dir.as_os_str()), &mut root).is_ok()
            && GetDriveTypeW(PCWSTR(root.as_ptr())) == 3 // DRIVE_FIXED
    }
}

struct FoundFile {
    path: PathBuf,
    created: i64,
    modified: i64,
    size: u64,
}

/// True for screenshots (`.png`), which the library shows next to the clips.
pub fn is_image(path: &Path) -> bool {
    path.extension().is_some_and(|x| x.eq_ignore_ascii_case("png"))
}

/// `.mp4` clips and `.png` screenshots in `dir` and one level of subfolders (ClipZero saves to `<dir>\<Game>\`).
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
            } else if path.extension().is_some_and(|x| x.eq_ignore_ascii_case("mp4")) || is_image(&path) {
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
    if is_image(path) {
        // A screenshot: its size from the PNG header, no length.
        let info = png::Decoder::new(BufReader::new(file)).read_info().ok()?.info().clone();
        return Some((0.0, info.width, info.height));
    }
    let size = file.metadata().ok()?.len();
    let mp4 = mp4::Mp4Reader::read_header(BufReader::new(file), size).ok()?;
    let video = mp4.tracks().values().find(|t| t.track_type().ok() == Some(mp4::TrackType::Video))?;
    Some((video.duration().as_secs_f64(), video.width() as u32, video.height() as u32))
}

/// Renames a clip or screenshot within its folder. `name` is the new file name without extension.
pub fn rename(path: &Path, name: &str) -> Result<PathBuf, String> {
    let name: String = name.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    let name = name.trim().trim_end_matches('.');
    if name.is_empty() {
        return Err("The name cannot be empty.".into());
    }
    let ext = path.extension().map_or("mp4".into(), |x| x.to_string_lossy());
    let new = path.with_file_name(format!("{name}.{ext}"));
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

/// A deleted clip waits under this extra extension (hidden from the library) while it can be
/// undone, then goes to the Recycle Bin.
const PENDING: &str = "deleted";

fn pending_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".");
    p.push(PENDING);
    p.into()
}

/// Hides a clip so the delete can still be undone. Returns the hidden file.
pub fn stage_delete(path: &Path) -> Result<PathBuf, String> {
    let hidden = pending_path(path);
    std::fs::rename(path, &hidden).map_err(|e| format!("Could not delete the clip: {e}"))?;
    Ok(hidden)
}

/// Brings back a clip hidden by [`stage_delete`].
pub fn undo_delete(path: &Path) -> Result<(), String> {
    if path.exists() {
        return Err(format!("\"{}\" already exists.", path.file_name().unwrap_or_default().to_string_lossy()));
    }
    std::fs::rename(pending_path(path), path).map_err(|e| format!("Could not restore the clip: {e}"))
}

/// Moves a clip hidden by [`stage_delete`] to the Recycle Bin, under its own name when free.
pub fn finish_delete(path: &Path) -> Result<(), String> {
    let hidden = pending_path(path);
    if !hidden.exists() {
        return Ok(()); // already undone
    }
    if !path.exists() && std::fs::rename(&hidden, path).is_ok() {
        return recycle(path);
    }
    recycle(&hidden)
}

/// Clips whose delete was never finished (ClipZero closed meanwhile), as their original paths.
fn leftover_deletes(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for d in std::iter::once(dir.to_path_buf()).chain(std::fs::read_dir(dir).into_iter().flatten().flatten().filter(|e| e.path().is_dir()).map(|e| e.path())) {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == PENDING) && p.file_stem().is_some_and(|s| {
                let s = s.to_string_lossy().to_lowercase();
                s.ends_with(".mp4") || s.ends_with(".png")
            }) {
                out.push(p.with_extension(""));
            }
        }
    }
    out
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
    /// Stars (true) or unstars clips.
    Favorite(Vec<PathBuf>, bool),
    /// Hides the clip; it can be undone until `FinishDelete`.
    Delete(PathBuf),
    UndoDelete(PathBuf),
    /// Moves a deleted clip to the Recycle Bin.
    FinishDelete(PathBuf),
}

pub enum Update {
    Clips(Vec<ClipInfo>),
    Error(String),
    /// A clip was deleted and can still be undone.
    Deleted(PathBuf),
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
                    if d != dir {
                        for p in leftover_deletes(&d) {
                            let _ = finish_delete(&p);
                        }
                    }
                    dir = d;
                    None
                }
                Command::Rename(path, name) => match rename(&path, &name) {
                    Ok(new) => index.move_favorite(&path, &new).err().map(|e| e.to_string()),
                    Err(e) => Some(e),
                },
                Command::Favorite(paths, on) => index.set_favorite(&paths, on).err().map(|e| e.to_string()),
                Command::Delete(path) => match stage_delete(&path) {
                    Ok(_) => {
                        on_update(Update::Deleted(path));
                        None
                    }
                    Err(e) => Some(e),
                },
                Command::UndoDelete(path) => undo_delete(&path).err(),
                Command::FinishDelete(path) => {
                    let _ = index.set_favorite(std::slice::from_ref(&path), false);
                    finish_delete(&path).err()
                }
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
        let clip = Clip { codec: Default::default(), entry: None, width: 64, height: 64, fps: 30, sequence_header: Some(header), video, audio: vec![] };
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

        // A deleted clip is hidden, can be brought back, and is found again if never finished.
        stage_delete(&renamed).unwrap();
        assert!(index.sync(&clips).unwrap().is_empty());
        assert_eq!(leftover_deletes(&clips), vec![renamed.clone()]);
        undo_delete(&renamed).unwrap();
        assert_eq!(index.sync(&clips).unwrap().len(), 1);
        assert!(leftover_deletes(&clips).is_empty());
        // Screenshots too.
        let shot = renamed.with_extension("png");
        std::fs::write(&shot, b"png").unwrap();
        stage_delete(&shot).unwrap();
        assert_eq!(leftover_deletes(&clips), vec![shot.clone()]);
        undo_delete(&shot).unwrap();
        std::fs::remove_file(&shot).unwrap();

        // Stars survive a rename.
        index.set_favorite(std::slice::from_ref(&renamed), true).unwrap();
        assert!(index.sync(&clips).unwrap()[0].favorite);
        let starred = rename(&renamed, "starred").unwrap();
        index.move_favorite(&renamed, &starred).unwrap();
        assert!(index.sync(&clips).unwrap()[0].favorite);
        let renamed = rename(&starred, "my_ clip").unwrap();
        index.move_favorite(&starred, &renamed).unwrap();

        // Another folder shows none of these clips.
        assert!(index.sync(&root.join("elsewhere")).unwrap().is_empty());
        drop(index);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cleanup_keeps_starred_and_newest() {
        let f = |name: &str, days: i64, mb: u64| FoundFile { path: name.into(), created: 100 * 86_400 - days * 86_400, modified: 0, size: mb << 20 };
        let clips = || vec![f("new", 0, 500), f("a", 5, 100), f("b", 20, 100), f("star", 40, 100), f("c", 60, 100)];
        // Stored with other capitals than the folder now has: still kept.
        let stars: std::collections::HashSet<PathBuf> = [PathBuf::from("STAR")].into();
        let now = 100 * 86_400;
        let names = |v: Vec<PathBuf>| v.into_iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert!(cleanup_plan(clips(), &stars, 0, 0, now).is_empty());
        // Older than 30 days: c (star is kept).
        assert_eq!(names(cleanup_plan(clips(), &stars, 0, 30 * 86_400, now)), ["c"]);
        // 900 MB total, limit 700 MB: oldest unstarred first (c, b).
        assert_eq!(names(cleanup_plan(clips(), &stars, 700 << 20, 0, now)), ["c", "b"]);
        // A limit below the newest clip removes everything but it and the starred one.
        assert_eq!(names(cleanup_plan(clips(), &stars, 1, 0, now)), ["c", "b", "a"]);
    }

    #[test]
    fn cleanup_only_touches_clipzero_clips_on_fixed_drives() {
        assert!(saved_by_clipzero(Path::new(r"C:\v\Game\Game 2026-12-03 12-00-00.mp4")));
        assert!(saved_by_clipzero(Path::new(r"C:\v\Game\Game 2026-12-03 12-00-00 (2) (trimmed).mp4")));
        assert!(!saved_by_clipzero(Path::new(r"C:\v\Game\my best play.mp4")));
        assert!(!saved_by_clipzero(Path::new(r"C:\v\holiday 2026-12-03.mp4")));
        assert!(on_fixed_drive(&std::env::temp_dir()));
        assert!(!on_fixed_drive(Path::new(r"\\no-such-server\share\clips")));
    }

    #[test]
    fn screenshots_are_listed_renamed_and_never_cleaned_up() {
        let dir = std::env::temp_dir().join(format!("clipzero_shots_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Game")).unwrap();
        let shot = dir.join(r"Game\Game 2026-12-03 12-00-00.png");
        let mut enc = png::Encoder::new(File::create(&shot).unwrap(), 3, 2);
        enc.set_color(png::ColorType::Rgb);
        enc.write_header().unwrap().write_image_data(&[0; 18]).unwrap();

        let db = dir.join("library.db");
        let clips = Index::open(&db).unwrap().sync(&dir).unwrap();
        assert_eq!(clips.len(), 1);
        assert_eq!((clips[0].duration, clips[0].width, clips[0].height, clips[0].game.as_str()), (0.0, 3, 2, "Game"));
        // Cleanup never removes screenshots, even past every limit.
        assert!(cleanup(&db, &dir, 1, 1).unwrap().is_empty());
        assert_eq!(rename(&shot, "nice view").unwrap().file_name().unwrap(), "nice view.png");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
