//! Moving clips over from other clipping apps (Medal, NVIDIA, Xbox Game Bar, Outplayed, ...)
//! into the clips folder, sorted by game, so the user keeps one copy of each.
//!
//! Each app's folder comes from its own settings when they are readable, else its default.
//! Only `.mp4` files move (what the library shows); they keep their names, so the storage
//! cleanup, which only touches names ClipZero gives clips, never deletes them.

use std::path::{Path, PathBuf};

/// One app's clips found on this PC.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub app: String,
    /// (clip, game it belongs to)
    pub clips: Vec<(PathBuf, String)>,
    pub bytes: u64,
}

/// Which files in an app's folder are its clips.
#[derive(Clone, Copy)]
enum Rule {
    /// Every `.mp4` (the folder belongs to the app).
    All,
    /// NVIDIA shares the Videos folder: only names like "Game 2024.01.31 - 18.20.05.02.DVR.mp4".
    Nvidia,
}

/// Folders inside an app's folder that hold no clips of its own (temporary files, editors' caches).
const SKIP_DIRS: &[&str] = &["tmp", "temp", ".thumbnails", "thumbnails", "cache", "databases", "editor", "projects", "screenshots"];

/// Folders that group clips without naming the game.
const CONTAINERS: &[&str] = &["clips", "edits", "imported", "recordings", "replays", "highlights", "videos", "captures"];

/// The other apps' clip folders on this PC.
fn locations() -> Vec<(&'static str, PathBuf, Rule)> {
    let videos = crate::settings::videos_dir();
    let appdata = PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default());
    let mut out = Vec::new();
    // Medal: Settings > PC Storage; C:\Medal by default (older versions: Videos\Medal).
    if let Some(dir) = medal_folder(&appdata.join(r"Medal\store\settings.json")) {
        out.push(("Medal", dir, Rule::All));
    }
    out.push(("Medal", PathBuf::from(r"C:\Medal"), Rule::All));
    out.push(("Medal", videos.join("Medal"), Rule::All));
    out.push(("NVIDIA", nvidia_folder().unwrap_or_else(|| videos.clone()), Rule::Nvidia));
    out.push(("Xbox Game Bar", videos.join("Captures"), Rule::All));
    out.push(("Outplayed", videos.join(r"Overwolf\Outplayed"), Rule::All));
    out.push(("Insights Capture", videos.join(r"Overwolf\Insights Capture"), Rule::All));
    out.push(("AMD ReLive", videos.join("Radeon ReLive"), Rule::All));
    out.push(("SteelSeries Moments", videos.join("SteelSeries Moments"), Rule::All));
    out
}

/// Clips of other apps on this PC, one entry per app that has any. Never looks inside `clips_dir`.
pub fn find(clips_dir: &Path) -> Vec<Found> {
    let mut out: Vec<Found> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    for (app, root, rule) in locations() {
        let key = PathBuf::from(root.to_string_lossy().to_lowercase());
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let mut found = scan(app, &root, rule, clips_dir);
        if let Some(f) = out.iter_mut().find(|f| f.app == app) {
            f.bytes += found.bytes;
            f.clips.append(&mut found.clips);
        } else if !found.clips.is_empty() {
            out.push(found);
        }
    }
    out.retain(|f| !f.clips.is_empty());
    out
}

/// Clips in a folder the user chose ("Choose a folder…" in Settings), named after the folder.
/// Clips not in a game's folder or named after one go into a game named after the folder.
pub fn find_in(dir: &Path, clips_dir: &Path) -> Option<Found> {
    let name = dir.file_name().map_or_else(|| dir.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned());
    Some(scan(&name, dir, Rule::All, clips_dir)).filter(|f| !f.clips.is_empty())
}

/// The clips one app keeps under `root` (up to three folders deep).
fn scan(app: &str, root: &Path, rule: Rule, clips_dir: &Path) -> Found {
    let mut found = Found { app: app.to_string(), clips: Vec::new(), bytes: 0 };
    let lower = |p: &Path| p.to_string_lossy().to_lowercase().trim_end_matches('\\').to_string() + "\\";
    let (root_l, ours) = (lower(root), lower(clips_dir));
    // ClipZero's own folder is never a source, nor is a folder it sits in (Videos, for NVIDIA) searched into it.
    if root_l.starts_with(&ours) {
        return found;
    }
    // Clips being saved right now stay until the next time.
    let recent = std::time::SystemTime::now() - std::time::Duration::from_secs(120);
    let mut dirs = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let path = e.path();
            let Ok(meta) = e.metadata() else { continue };
            let name = e.file_name().to_string_lossy().to_lowercase();
            if meta.is_dir() {
                if depth < 3 && !SKIP_DIRS.contains(&name.as_str()) && lower(&path) != ours {
                    dirs.push((path, depth + 1));
                }
                continue;
            }
            let clip = name.ends_with(".mp4") && meta.modified().is_ok_and(|t| t < recent);
            if !clip || matches!(rule, Rule::Nvidia) && !nvidia_name(&name) {
                continue;
            }
            let game = game_for(root, &path).unwrap_or_else(|| app.to_string());
            // Already copied over (same name, size and date): not offered again.
            let ours = clips_dir.join(crate::app::sanitize(&game)).join(e.file_name());
            if std::fs::metadata(&ours).is_ok_and(|m| m.len() == meta.len() && m.modified().ok() == meta.modified().ok()) {
                continue;
            }
            found.bytes += meta.len();
            found.clips.push((path.clone(), game));
        }
    }
    found.clips.sort();
    found
}

/// The game a clip belongs to: the first folder below the app's that isn't a plain container
/// ("Clips\Valorant\x.mp4"), else what its name starts with ("Valorant 2024-01-31 ...mp4").
fn game_for(root: &Path, clip: &Path) -> Option<String> {
    let rel = clip.strip_prefix(root).ok()?;
    let folders = rel.parent().into_iter().flat_map(|p| p.components()).map(|c| c.as_os_str().to_string_lossy().into_owned());
    folders.into_iter().find(|f| !CONTAINERS.contains(&f.to_lowercase().as_str())).or_else(|| name_game(&clip.file_stem()?.to_string_lossy()))
}

/// The game in a clip's file name: what comes before its date ("Valorant 2024.01.31 - 18.20.05",
/// "MedalTVValorant20240131182005"); None when the name starts with the date or is only an app prefix.
fn name_game(stem: &str) -> Option<String> {
    let mut s = stem;
    for prefix in ["MedalTV", "Replay_", "Replay ", "Replay", "Recording_", "Clip_"] {
        // get(): a name in another script can have a character across the prefix's length.
        if s.len() > prefix.len() && s.get(..prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(prefix)) {
            s = &s[prefix.len()..];
        }
    }
    let end = s.find(|c: char| c.is_ascii_digit()).unwrap_or(s.len());
    let game = s[..end].trim_matches(|c: char| c == ' ' || c == '-' || c == '_' || c == '.').trim();
    (game.chars().count() >= 2).then(|| game.to_string())
}

/// NVIDIA ShadowPlay names: "<Game> YYYY.MM.DD - HH.MM.SS.xx[.DVR].mp4".
fn nvidia_name(name: &str) -> bool {
    const MASK: &[u8] = b"0000.00.00 - 00.00.00";
    name.as_bytes().windows(MASK.len()).any(|w| w.iter().zip(MASK).all(|(c, m)| if *m == b'0' { c.is_ascii_digit() } else { c == m }))
}

/// Medal's capture folder, from its settings ("clipFolder").
fn medal_folder(settings: &Path) -> Option<PathBuf> {
    let json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(settings).ok()?).ok()?;
    json["clipFolder"].as_str().filter(|s| !s.is_empty()).map(PathBuf::from)
}

/// NVIDIA's save folder (ShadowPlay/NVIDIA App), a UTF-16 string in the registry.
fn nvidia_folder() -> Option<PathBuf> {
    use windows::{
        Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RegGetValueW},
        core::w,
    };
    let mut buf = [0u16; 520];
    let mut bytes = size_of_val(&buf) as u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, w!(r"Software\NVIDIA Corporation\Global\ShadowPlay\NVSPCAPS"), w!("DefaultPathW"), RRF_RT_REG_BINARY, None, Some(buf.as_mut_ptr().cast()), Some(&mut bytes))
    };
    if r.is_err() {
        return None;
    }
    let s = String::from_utf16_lossy(&buf[..bytes as usize / 2]);
    let s = s.trim_end_matches('\0').trim();
    (!s.is_empty()).then(|| PathBuf::from(s))
}

/// Moves (or with `copy`, copies) clips into `clips_dir\<Game>\`, keeping their names (a number
/// is added if one is taken). A move across drives copies first and removes the original only
/// once the copy is complete. Returns how many were done; a clip that can't be (open in its app) stays.
pub fn move_clips(clips: &[(PathBuf, String)], clips_dir: &Path, copy: bool) -> usize {
    use windows::{
        Win32::Storage::FileSystem::{MOVEFILE_COPY_ALLOWED, MOVEFILE_WRITE_THROUGH, MoveFileExW},
        core::HSTRING,
    };
    let mut moved = 0;
    for (from, game) in clips {
        let dir = clips_dir.join(crate::app::sanitize(game));
        if std::fs::create_dir_all(&dir).is_err() {
            continue;
        }
        let stem = from.file_stem().unwrap_or_default().to_string_lossy();
        let Some(to) = (1..1000).map(|i| dir.join(if i == 1 { format!("{stem}.mp4") } else { format!("{stem} ({i}).mp4") })).find(|p| !p.exists()) else { continue };
        let ok = if copy {
            // Copied under a temporary name, so an interrupted copy never leaves a broken clip.
            let part = to.with_extension("mp4.part");
            std::fs::copy(from, &part).and_then(|_| std::fs::rename(&part, &to)).inspect_err(|_| {
                let _ = std::fs::remove_file(&part);
            }).map_err(|e| e.to_string())
        } else {
            unsafe { MoveFileExW(&HSTRING::from(from.as_os_str()), &HSTRING::from(to.as_os_str()), MOVEFILE_COPY_ALLOWED | MOVEFILE_WRITE_THROUGH) }.map_err(|e| e.to_string())
        };
        match ok {
            Ok(()) => moved += 1,
            Err(e) => crate::log::log(format!("import: could not {} {}: {e}", if copy { "copy" } else { "move" }, from.display())),
        }
    }
    moved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn games_come_from_folders_or_names() {
        let root = Path::new(r"C:\Medal");
        assert_eq!(game_for(root, Path::new(r"C:\Medal\Clips\VALORANT\MedalTVValorant20240131.mp4")).as_deref(), Some("VALORANT"));
        assert_eq!(game_for(root, Path::new(r"C:\Medal\Clips\MedalTVFortnite20240131182005.mp4")).as_deref(), Some("Fortnite"));
        let videos = Path::new(r"C:\Users\x\Videos");
        assert_eq!(game_for(&videos.join("Captures"), &videos.join(r"Captures\Minecraft 2024-01-31 18-20-05.mp4")).as_deref(), Some("Minecraft"));
        assert_eq!(game_for(videos, &videos.join(r"Apex Legends\Apex Legends 2024.01.31 - 18.20.05.02.DVR.mp4")).as_deref(), Some("Apex Legends"));
        assert_eq!(game_for(&videos.join("Radeon ReLive"), &videos.join(r"Radeon ReLive\Replay_2024.01.31-18.20.mp4")), None);
        assert_eq!(name_game("原神原神 2024-01-31").as_deref(), Some("原神原神"), "names in other scripts");
        assert!(nvidia_name("apex legends 2024.01.31 - 18.20.05.02.dvr.mp4"));
        assert!(!nvidia_name("2025-09-09 21-39-15.mp4"));
    }

    /// Prints what would be offered on this PC (apps, counts, games), moving nothing.
    #[test]
    #[ignore = "reads this PC's folders"]
    fn lists_this_pcs_clips() {
        for f in find(&crate::settings::Settings::default().clips_dir) {
            let games: std::collections::BTreeSet<_> = f.clips.iter().map(|(_, g)| g.as_str()).collect();
            println!("{}: {} clips, {} bytes, games {games:?}", f.app, f.clips.len(), f.bytes);
        }
    }

    #[test]
    fn finds_and_moves_clips_but_not_its_own() {
        let base = std::env::temp_dir().join(format!("clipzero_import_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (medal, videos, ours) = (base.join("Medal"), base.join("Videos"), base.join(r"Videos\ClipZero"));
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let file = |p: PathBuf| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"clip").unwrap();
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(old).unwrap();
            p
        };
        file(medal.join(r"Clips\Rocket League\MedalTVRocketLeague20240131.mp4"));
        file(medal.join(r"Clips\tmp\partial.mp4"));
        file(medal.join(r"Thumbnails\x.jpg"));
        file(videos.join(r"Apex Legends\Apex Legends 2024.01.31 - 18.20.05.02.DVR.mp4"));
        file(videos.join(r"AnyDesk\session.mp4")); // not NVIDIA's
        file(ours.join(r"Apex Legends\Apex Legends 2024.01.31 - 18.20.05.03.DVR.mp4")); // already ClipZero's
        std::fs::write(file(ours.join(r"Apex Legends\Apex Legends 2024.01.31 - 18.20.05.02.DVR.mp4")), b"another clip").unwrap(); // same name as the NVIDIA one, not the same clip

        let m = scan("Medal", &medal, Rule::All, &ours);
        assert_eq!(m.clips, vec![(medal.join(r"Clips\Rocket League\MedalTVRocketLeague20240131.mp4"), "Rocket League".to_string())]);
        assert_eq!(m.bytes, 4);
        let n = scan("NVIDIA", &videos, Rule::Nvidia, &ours);
        assert_eq!(n.clips.iter().map(|(_, g)| g.as_str()).collect::<Vec<_>>(), ["Apex Legends"]);
        assert!(scan("NVIDIA", &ours, Rule::Nvidia, &ours).clips.is_empty(), "never imports from its own folder");
        assert_eq!(find_in(&medal, &ours).map(|f| f.app), Some("Medal".to_string()), "a chosen folder is named after itself");
        assert!(find_in(&ours, &ours).is_none(), "choosing the clips folder finds nothing");

        let copied = base.join("Copied");
        assert_eq!(move_clips(&m.clips, &copied, true), 1);
        assert!(copied.join(r"Rocket League\MedalTVRocketLeague20240131.mp4").exists() && m.clips[0].0.exists(), "a copy keeps the original");
        assert!(scan("Medal", &medal, Rule::All, &copied).clips.is_empty(), "copied clips aren't offered again");
        assert_eq!(move_clips(&[m.clips, n.clips].concat(), &ours, false), 2);
        assert!(ours.join(r"Rocket League\MedalTVRocketLeague20240131.mp4").exists());
        assert!(ours.join(r"Apex Legends\Apex Legends 2024.01.31 - 18.20.05.02.DVR (2).mp4").exists(), "a taken name gets a number");
        assert!(!medal.join(r"Clips\Rocket League\MedalTVRocketLeague20240131.mp4").exists(), "moved, not copied");
        let _ = std::fs::remove_dir_all(&base);
    }
}
