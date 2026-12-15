//! User settings, stored as JSON in `%APPDATA%\ClipZero\settings.json`.
//!
//! Unknown or missing fields fall back to defaults, so old files keep working.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use windows::Win32::{
    System::Com::CoTaskMemFree,
    UI::Shell::{FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
};

use crate::games::Game;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptureMode {
    /// Capture only the game window (other windows never end up in clips).
    #[default]
    Window,
    /// Capture the whole monitor the game is on.
    Monitor,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    /// S3-compatible object storage: Cloudflare R2, Backblaze B2, Amazon S3, MinIO, …
    #[default]
    S3,
    Drive,
}

/// A cloud storage provider. Its secret (S3 secret key or Google refresh token) is kept in
/// Windows Credential Manager under the provider's id, never in this file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Provider {
    pub id: String,
    pub kind: ProviderKind,
    pub enabled: bool,
    /// S3: key prefix; Google Drive: folder name.
    pub folder: String,
    pub endpoint: String,
    /// Empty = derived from the endpoint.
    pub region: String,
    pub bucket: String,
    pub access_key_id: String,
    /// Base URL for public links (e.g. an R2 public bucket); empty = 7-day presigned links.
    pub public_url: String,
    /// Google OAuth client; empty = the one built into the release.
    pub client_id: String,
    /// The signed-in Google account, shown in the UI.
    pub account: String,
    /// Google Drive: anyone with the link can view uploaded clips.
    pub share_links: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Length of the replay buffer, i.e. how much a saved clip contains.
    pub replay_seconds: u32,
    pub fps: u32,
    pub bitrate_mbps: u32,
    /// Output height (e.g. 1080). null = the monitor's native resolution.
    pub height: Option<u32>,
    /// "auto" or part of the hardware encoder's name, e.g. "NVIDIA", "AMD", "Quick Sync".
    pub encoder: String,
    /// Video format of new clips. HEVC and AV1 are offered when the PC can encode and play them.
    pub codec: crate::mux::Codec,
    pub capture: CaptureMode,
    /// Desktop mode: always record the monitor in use instead of waiting for a game.
    pub desktop_mode: bool,
    pub system_audio: bool,
    /// Record only the game's own sounds (not voice chat or music) when Windows supports it.
    pub game_audio_only: bool,
    pub microphone: bool,
    /// Audio endpoint ids; null follows the Windows default device.
    pub system_audio_device: Option<String>,
    pub microphone_device: Option<String>,
    /// How loud each track is recorded, in percent (100 = as captured, at most 200).
    pub system_volume: u32,
    pub microphone_volume: u32,
    /// Global hotkey that saves a clip, e.g. "F8", "Alt+F10", "Ctrl+Shift+S".
    pub hotkey: String,
    /// Global hotkey that saves a screenshot of the game being recorded.
    pub screenshot_hotkey: String,
    pub clips_dir: PathBuf,
    pub launch_on_startup: bool,
    pub notifications: bool,
    /// Games to record in addition to the built-in list.
    pub custom_games: Vec<Game>,
    /// Executable names (e.g. "javaw.exe") never to record.
    pub excluded_games: Vec<String>,
    /// The "still running in the tray" hint was shown after the window was first closed.
    pub close_hint_shown: bool,
    pub providers: Vec<Provider>,
    /// Upload every new clip to all enabled providers.
    pub auto_upload: bool,
    /// Move the local file to the Recycle Bin once every enabled provider has it.
    pub delete_after_upload: bool,
    pub upload_on_metered: bool,
    /// Look for a new version at startup and once a day (installs only when asked).
    pub check_updates: bool,
    /// The newest version already announced in a notification, so it is announced once.
    pub update_notified: String,
    /// Light window theme instead of dark.
    pub light_mode: bool,
    /// Index into the window's accent colors (0 = yellow).
    pub accent: u32,
    /// Transitions and hover animations in the window.
    pub animations: bool,
    /// Where each game's executable was last seen (game name → .exe), for its icon.
    pub game_paths: BTreeMap<String, PathBuf>,
    /// Compress & Share: index into [`crate::share::PRESETS`], or `share::CUSTOM`.
    pub share_preset: u32,
    /// Size for the Custom preset, in MB.
    pub share_custom_mb: f64,
    pub share_mode: crate::share::Mode,
    /// Compress every new clip with the default preset, so sharing it is instant.
    pub share_auto: bool,
    /// Hold automatic compression while a game is being recorded.
    pub share_defer: bool,
    /// Days a compressed copy is kept after it was last shared.
    pub share_keep_days: u32,
    /// Window zoom (Ctrl + and Ctrl -), 1.0 = 100%.
    pub zoom: f32,
    /// A short sound when a clip is saved.
    pub save_sound: bool,
    /// Storage cleanup: keep the clips folder under this many GB (0 = no limit).
    pub cleanup_gb: u32,
    /// Storage cleanup: clips older than this many days go to the Recycle Bin (0 = never).
    pub cleanup_days: u32,
    /// Developer mode: more detail in the log (detection, recording settings, playback).
    pub developer_mode: bool,
    /// Other clipping apps whose clips the user doesn't want moved over (not asked about again).
    pub import_never: Vec<String>,
    /// Send anonymous usage statistics (see `telemetry.rs`; opt out in Settings › About).
    pub telemetry: bool,
    /// The one-time notice that statistics are shared was shown.
    pub telemetry_notice_shown: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            replay_seconds: 30,
            fps: 60,
            bitrate_mbps: 20,
            height: None,
            encoder: "auto".into(),
            codec: Default::default(),
            capture: CaptureMode::Window,
            desktop_mode: false,
            system_audio: true,
            game_audio_only: false,
            microphone: true,
            system_audio_device: None,
            microphone_device: None,
            system_volume: 100,
            microphone_volume: 100,
            hotkey: "F8".into(),
            screenshot_hotkey: "F7".into(),
            clips_dir: videos_dir().join("ClipZero"),
            launch_on_startup: false,
            notifications: true,
            custom_games: Vec::new(),
            excluded_games: Vec::new(),
            close_hint_shown: false,
            providers: Vec::new(),
            auto_upload: false,
            delete_after_upload: false,
            upload_on_metered: false,
            check_updates: true,
            update_notified: String::new(),
            light_mode: false,
            accent: 0,
            animations: true,
            game_paths: BTreeMap::new(),
            share_preset: 0,
            share_custom_mb: 25.0,
            share_mode: crate::share::Mode::Balanced,
            share_auto: false,
            share_defer: true,
            share_keep_days: 7,
            zoom: 1.0,
            save_sound: true,
            cleanup_gb: 0,
            cleanup_days: 0,
            developer_mode: false,
            import_never: Vec::new(),
            telemetry: true,
            telemetry_notice_shown: false,
        }
    }
}

pub(crate) fn videos_dir() -> PathBuf {
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None) {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as _));
            if !s.is_empty() {
                return s.into();
            }
        }
    }
    PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join("Videos")
}

/// `%APPDATA%\ClipZero`
pub fn app_dir() -> PathBuf {
    PathBuf::from(std::env::var("APPDATA").unwrap_or_else(|_| ".".into())).join("ClipZero")
}

/// The replay buffer's limit in megabits (4 GB).
const MAX_BUFFER_MBIT: u32 = 32_000;

impl Settings {
    pub fn path() -> PathBuf {
        app_dir().join("settings.json")
    }

    /// Loads settings, creating the file with defaults if it does not exist.
    /// A file that fails to parse is left untouched (the error is returned with defaults).
    pub fn load() -> (Self, Option<String>) {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> (Self, Option<String>) {
        match std::fs::read_to_string(path) {
            // Some editors (and Windows PowerShell) write a UTF-8 BOM, which JSON parsers reject.
            Ok(text) => match serde_json::from_str::<Settings>(text.trim_start_matches('\u{feff}')) {
                Ok(s) => (s.sanitized(), None),
                Err(e) => (Self::default(), Some(format!("{} is invalid ({e}); using defaults", path.display()))),
            },
            Err(_) => {
                let s = Self::default();
                let err = s.save_to(path).err().map(|e| format!("could not write {}: {e}", path.display()));
                (s, err)
            }
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&Self::path())
    }

    fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Written beside and renamed over the old file, so a crash mid-write never leaves it half written.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(&tmp, path)
    }

    /// Clamps values to ranges the pipeline supports. The replay buffer stays under 4 GB
    /// (seconds x bitrate), which keeps RAM use sane and saved clips under the MP4 32-bit limit.
    pub fn sanitized(mut self) -> Self {
        self.fps = self.fps.clamp(10, 240);
        self.bitrate_mbps = self.bitrate_mbps.clamp(1, 150);
        self.replay_seconds = self.replay_seconds.clamp(5, (MAX_BUFFER_MBIT / self.bitrate_mbps).min(1800));
        self.system_volume = self.system_volume.min(crate::audio::MAX_VOLUME);
        self.microphone_volume = self.microphone_volume.min(crate::audio::MAX_VOLUME);
        self.height = self.height.map(|h| h.clamp(240, 4320));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_file_fills_defaults_and_clamps() {
        let path = std::env::temp_dir().join("clipzero_settings_test.json");
        std::fs::write(&path, "\u{feff}{ \"fps\": 1000, \"hotkey\": \"Alt+F10\", \"custom_games\": [{\"name\": \"My Game\", \"exe\": \"mygame.exe\"}] }").unwrap();
        let (s, err) = Settings::load_from(&path);
        assert!(err.is_none());
        assert_eq!((s.fps, s.hotkey.as_str(), s.replay_seconds), (240, "Alt+F10", 30));
        assert_eq!((s.system_volume, s.microphone_volume), (100, 100), "files from before the volumes keep their sound");
        assert_eq!(Settings { system_volume: 0, microphone_volume: 900, ..Default::default() }.sanitized().microphone_volume, 200);
        assert_eq!(s.custom_games[0].exe, "mygame.exe");
        assert!(!s.desktop_mode, "desktop mode is off unless turned on");
        s.save_to(&path).unwrap();
        assert!(!path.with_extension("json.tmp").exists(), "the temporary file is renamed into place");
        assert_eq!(Settings::load_from(&path).0, s, "saving over an existing file");

        // Custom values beyond what the pipeline can hold are pulled back.
        let s = Settings { replay_seconds: 600, bitrate_mbps: 150, ..Default::default() }.sanitized();
        assert_eq!((s.replay_seconds, s.bitrate_mbps), (213, 150), "4 GB at 150 Mbps");
        assert_eq!(Settings { replay_seconds: 99_999, bitrate_mbps: 6, ..Default::default() }.sanitized().replay_seconds, 1800);
        assert_eq!(Settings { replay_seconds: 75, fps: 75, ..Default::default() }.sanitized().replay_seconds, 75, "in range: unchanged");

        std::fs::write(&path, "{ not json").unwrap();
        let (s, err) = Settings::load_from(&path);
        assert!(err.is_some());
        assert_eq!(s, Settings::default());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json", "a broken file must not be overwritten");
        std::fs::remove_file(path).ok();
    }
}
