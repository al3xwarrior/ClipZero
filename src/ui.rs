//! Main window (Slint). It is created when opened and dropped when closed, so a
//! closed window costs no memory or rendering. The app ([`crate::app`]) owns it
//! and pushes state in; window callbacks reach the app through
//! [`crate::app::with_app`].

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use slint::{ComponentHandle, Image, Model, ModelNotify, ModelRc, ModelTracker, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel};
use windows::{
    Win32::{
        Foundation::{FILETIME, HWND, SYSTEMTIME},
        Graphics::{
            Dwm::{DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
            Gdi::{BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits, GetObjectW, HBITMAP, ReleaseDC},
        },
        Storage::{EnhancedStorage::PKEY_FileDescription, FileSystem::GetDiskFreeSpaceExW},
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree},
            Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
        },
        UI::{
            Shell::{
                Common::COMDLG_FILTERSPEC, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem2, IShellItemImageFactory, SHCreateItemFromParsingName,
                SIGDN_FILESYSPATH, SIIGBF_THUMBNAILONLY, ShellExecuteW,
            },
            WindowsAndMessaging::{SW_SHOWNORMAL, SetForegroundWindow},
        },
    },
    core::{BOOL, HSTRING, w},
};

use crate::{
    app::{with_app, with_ui},
    audio, encoder,
    games::{self, Game},
    library::{ClipInfo, Command, Library, Update},
    settings::{CaptureMode, Settings, app_dir},
};

slint::include_modules!();

/// Decoded thumbnails kept in memory (about 350 KB each), least recently used dropped first.
const THUMB_CACHE: usize = 120;
/// Requested thumbnail size (fits a card on a 150% display).
const THUMB_SIZE: (i32, i32) = (400, 225);
const HOME_ROWS: usize = 2;

pub struct Ui {
    pub window: MainWindow,
    library: Library,
    all: Vec<ClipInfo>,
    game_names: Vec<String>,
    library_grid: Rc<Grid>,
    recent_grid: Rc<Grid>,
    thumbs: Rc<ThumbCache>,
    choices: Choices,
    /// (exe, custom) for each row of the Games page.
    game_rows: Vec<(String, bool)>,
    clips_dir: PathBuf,
    quality: String,
    recording_since: Rc<Cell<Option<Instant>>>,
    clock: Timer,
    toast_timer: Timer,
}

impl Ui {
    pub fn new(settings: &Settings) -> Result<Self, slint::PlatformError> {
        let window = MainWindow::new()?;
        window.set_version(env!("CARGO_PKG_VERSION").into());

        let thumbs = Rc::new(ThumbCache::new(spawn_thumbnailer()));
        let library_grid = Rc::new(Grid::new(thumbs.clone(), None));
        let recent_grid = Rc::new(Grid::new(thumbs.clone(), Some(HOME_ROWS)));
        window.set_library_rows(ModelRc::from(library_grid.clone() as Rc<dyn Model<Data = ClipRow>>));
        window.set_recent_rows(ModelRc::from(recent_grid.clone() as Rc<dyn Model<Data = ClipRow>>));

        window.on_quick_clip(|| with_app(|a| a.save_clip()));
        window.on_columns_changed(|n| with_ui(move |ui| ui.set_columns(n.max(1) as usize)));
        window.on_filter_changed(|| with_ui(|ui| ui.refresh_library()));
        window.on_settings_changed(|| {
            with_app(|a| {
                let Some(ui) = &a.ui else { return };
                let new = ui.read_settings(&a.settings);
                a.set_settings(new);
            })
        });
        window.on_hotkey_for_key(|text, ctrl, alt, shift, win| hotkey_for_key(&text, ctrl, alt, shift, win).into());
        window.on_hotkey_capturing(|on| with_app(move |a| if on { a.suspend_hotkey() } else { a.apply_settings() }));
        window.on_game_toggled(|i, on| {
            with_app(move |a| {
                let Some((exe, _)) = a.ui.as_ref().and_then(|ui| ui.game_rows.get(i as usize).cloned()) else { return };
                a.update_settings(|s| {
                    s.excluded_games.retain(|e| !e.eq_ignore_ascii_case(&exe));
                    if !on {
                        s.excluded_games.push(exe);
                    }
                });
            })
        });
        window.on_game_removed(|i| {
            with_app(move |a| {
                let Some((exe, true)) = a.ui.as_ref().and_then(|ui| ui.game_rows.get(i as usize).cloned()) else { return };
                a.update_settings(|s| {
                    s.custom_games.retain(|g| !g.exe.eq_ignore_ascii_case(&exe));
                    s.excluded_games.retain(|e| !e.eq_ignore_ascii_case(&exe));
                });
            })
        });
        let weak = window.as_weak();
        window.on_add_game(move || {
            let owner = weak.upgrade().and_then(|w| hwnd(&w)).map_or(0, |h| h.0 as isize);
            pick_path(owner, false, |path| {
                let Some(exe) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else { return };
                let name = file_description(&path).unwrap_or_else(|| path.file_stem().unwrap_or_default().to_string_lossy().into_owned());
                with_app(move |a| {
                    a.update_settings(|s| {
                        s.custom_games.retain(|g| !g.exe.eq_ignore_ascii_case(&exe));
                        s.excluded_games.retain(|e| !e.eq_ignore_ascii_case(&exe));
                        s.custom_games.push(Game { name: name.clone(), exe, title_contains: None });
                    });
                    if let Some(ui) = &a.ui {
                        ui.toast(&format!("{name} added. It is recorded whenever it is in front."));
                    }
                });
            });
        });
        let weak = window.as_weak();
        window.on_change_folder(move || {
            let owner = weak.upgrade().and_then(|w| hwnd(&w)).map_or(0, |h| h.0 as isize);
            pick_path(owner, true, |dir| with_app(move |a| a.update_settings(|s| s.clips_dir = dir)));
        });
        window.on_open_folder(|| with_app(|a| a.open_clips_folder()));
        window.on_open_logs(|| crate::app::open_in_explorer(&app_dir(), false));

        let actions = window.global::<ClipActions>();
        actions.on_open(|path| shell_open(Path::new(path.as_str())));
        actions.on_show_in_folder(|path| crate::app::open_in_explorer(Path::new(path.as_str()), true));
        actions.on_rename(|path, name| with_ui(move |ui| ui.library.send(Command::Rename(path.as_str().into(), name.into()))));
        actions.on_delete(|path| with_ui(move |ui| ui.library.send(Command::Delete(path.as_str().into()))));

        let library = Library::spawn(app_dir().join("library.db"), |update| {
            let _ = slint::invoke_from_event_loop(move || with_ui(move |ui| ui.on_library(update)));
        });
        let mut ui = Self {
            window,
            library,
            all: Vec::new(),
            game_names: Vec::new(),
            library_grid,
            recent_grid,
            thumbs,
            choices: Choices::default(),
            game_rows: Vec::new(),
            clips_dir: PathBuf::new(),
            quality: String::new(),
            recording_since: Rc::new(Cell::new(None)),
            clock: Timer::default(),
            toast_timer: Timer::default(),
        };
        ui.load_settings(settings);
        ui.sync();
        Ok(ui)
    }

    /// Shows the window (on `page`, if given) and brings it to the front.
    pub fn show(&self, page: Option<i32>) {
        if let Some(p) = page {
            self.window.set_page(p);
        }
        if let Err(e) = self.window.show() {
            crate::log::log(format!("cannot show window: {e}"));
            return;
        }
        // Restore it if minimized (also overrides a minimized start requested by the launcher).
        self.window.window().set_minimized(false);
        if let Some(h) = hwnd(&self.window) {
            unsafe {
                // Dark title bar matching the window background (Windows 11; ignored elsewhere).
                let dark = BOOL(1);
                let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as _, size_of::<BOOL>() as u32);
                let caption = 0x0010_1010u32;
                let _ = DwmSetWindowAttribute(h, DWMWA_CAPTION_COLOR, &caption as *const _ as _, 4);
                let _ = SetForegroundWindow(h);
            }
        }
    }

    /// Rescans the clips folder in the background.
    pub fn sync(&self) {
        self.library.send(Command::Sync(self.clips_dir.clone()));
    }

    pub fn toast(&self, msg: &str) {
        self.window.set_toast(msg.into());
        let weak = self.window.as_weak();
        self.toast_timer.start(TimerMode::SingleShot, Duration::from_secs(4), move || {
            if let Some(w) = weak.upgrade() {
                w.set_toast("".into());
            }
        });
    }

    /// kind: 0 idle, 1 recording, 2 paused, 3 problem. `recording`: game and start time.
    pub fn set_status(&self, kind: i32, text: &str, detail: &str, recording: Option<(&str, Instant)>) {
        let w = &self.window;
        w.set_status_kind(kind);
        w.set_status_text(text.into());
        w.set_status_detail(detail.into());
        w.set_recording(recording.is_some());
        w.set_recording_game(recording.map_or("", |r| r.0).into());
        let since = recording.map(|r| r.1);
        self.recording_since.set(since);
        let tick = {
            let (weak, since) = (w.as_weak(), self.recording_since.clone());
            move || {
                if let (Some(w), Some(t)) = (weak.upgrade(), since.get()) {
                    w.set_recording_time(clock(t.elapsed().as_secs()).into());
                }
            }
        };
        tick();
        if since.is_some() {
            self.clock.start(TimerMode::Repeated, Duration::from_secs(1), tick);
        } else {
            self.clock.stop();
        }
    }

    fn on_library(&mut self, update: Update) {
        match update {
            Update::Error(e) => self.toast(&e),
            Update::Clips(clips) => {
                self.all = clips;
                let mut names: Vec<String> = self.all.iter().map(|c| game_label(&c.game).to_string()).collect();
                names.sort_by_key(|n| n.to_lowercase());
                names.dedup();
                // Keep the selected game across updates.
                let selected = (self.window.get_game_filter() as usize).checked_sub(1).and_then(|i| self.game_names.get(i).cloned());
                let index = selected.and_then(|s| names.iter().position(|n| *n == s)).map_or(0, |i| i + 1);
                let options: Vec<SharedString> = std::iter::once("All games".into()).chain(names.iter().map(SharedString::from)).collect();
                self.window.set_game_filter_options(ModelRc::new(VecModel::from(options)));
                self.window.set_game_filter(index as i32);
                self.game_names = names;
                self.window.set_clip_count(self.all.len() as i32);
                self.recent_grid.set(self.all.clone());
                self.refresh_library();
                self.refresh_stats();
            }
        }
    }

    fn set_columns(&self, n: usize) {
        self.library_grid.set_columns(n);
        self.recent_grid.set_columns(n);
    }

    fn refresh_library(&self) {
        let w = &self.window;
        let query = w.get_search().to_lowercase();
        let game = (w.get_game_filter() as usize).checked_sub(1).and_then(|i| self.game_names.get(i));
        let max_age = match w.get_date_filter() {
            1 => 86_400,
            2 => 7 * 86_400,
            3 => 30 * 86_400,
            _ => i64::MAX,
        };
        let now = unix_now();
        let mut view: Vec<ClipInfo> = self
            .all
            .iter()
            .filter(|c| game.is_none_or(|g| game_label(&c.game) == g))
            .filter(|c| now - c.created <= max_age)
            .filter(|c| query.is_empty() || title(c).to_lowercase().contains(&query) || c.game.to_lowercase().contains(&query))
            .cloned()
            .collect();
        match w.get_sort() {
            1 => view.sort_by_key(|c| c.created),
            2 => view.sort_by_key(|c| std::cmp::Reverse(c.size)),
            3 => view.sort_by(|a, b| b.duration.total_cmp(&a.duration)),
            _ => view.sort_by_key(|c| std::cmp::Reverse(c.created)),
        }
        let summary = match (view.len(), self.all.len()) {
            (_, 0) => "Your game clips, ready to share.".to_string(),
            (n, total) if n == total => format!("{total} clips · {}", size(self.all.iter().map(|c| c.size).sum())),
            (n, total) => format!("{n} of {total} clips"),
        };
        w.set_library_summary(summary.into());
        self.library_grid.set(view);
    }

    fn refresh_stats(&self) {
        let total: u64 = self.all.iter().map(|c| c.size).sum();
        let secs: f64 = self.all.iter().map(|c| c.duration).sum();
        let minutes = (secs / 60.0).round() as u64;
        self.window.set_stats(Stats {
            clips: self.all.len().to_string().into(),
            storage: size(total).into(),
            duration: if minutes >= 60 { format!("{} h {} min", minutes / 60, minutes % 60) } else { format!("{minutes} min") }.into(),
            quality: self.quality.clone().into(),
        });

        // Storage page.
        self.window.set_clips_size(format!("{} in {} clips", size(total), self.all.len()).into());
        let (drive_total, free) = disk_space(&self.clips_dir);
        if drive_total > 0 {
            let drive = self.clips_dir.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
            self.window.set_drive_text(format!("{} free of {} on {drive}  ·  folder: {}", size(free), size(drive_total), self.clips_dir.display()).into());
            self.window.set_drive_fraction(1.0 - free as f32 / drive_total as f32);
        }
        let mut by_game: HashMap<&str, (usize, u64)> = HashMap::new();
        for c in &self.all {
            let e = by_game.entry(game_label(&c.game)).or_default();
            e.0 += 1;
            e.1 += c.size;
        }
        let mut usage: Vec<(&str, usize, u64)> = by_game.into_iter().map(|(g, (n, b))| (g, n, b)).collect();
        usage.sort_by_key(|u| std::cmp::Reverse(u.2));
        let max = usage.first().map_or(1, |u| u.2.max(1));
        let rows: Vec<GameUsage> = usage
            .iter()
            .map(|(g, n, b)| GameUsage { name: (*g).into(), detail: format!("{n} clip{} · {}", if *n == 1 { "" } else { "s" }, size(*b)).into(), fraction: *b as f32 / max as f32 })
            .collect();
        self.window.set_usage(ModelRc::new(VecModel::from(rows)));
    }

    pub fn on_thumbnail(&self, path: PathBuf, pixels: Option<SharedPixelBuffer<Rgba8Pixel>>) {
        let Some(pixels) = pixels else { return };
        self.thumbs.insert(path.clone(), Image::from_rgba8(pixels));
        self.library_grid.changed(&path);
        self.recent_grid.changed(&path);
    }

    /// Fills every settings control from `s`.
    pub fn load_settings(&mut self, s: &Settings) {
        let fps_labels = |v: &u32| format!("{v} FPS");
        let length_label = |v: &u32| match v {
            v if v % 60 == 0 => format!("{} minute{}", v / 60, if *v == 60 { "" } else { "s" }),
            v => format!("{v} seconds"),
        };
        let res_label = |v: &Option<u32>| match v {
            None => "Native (monitor)".to_string(),
            Some(2160) => "2160p (4K)".into(),
            Some(1440) => "1440p (2K)".into(),
            Some(h) => format!("{h}p"),
        };
        let encoders = encoder::list_encoders();
        let outputs = audio::list_devices(audio::Source::System);
        let inputs = audio::list_devices(audio::Source::Microphone);
        let device_choice = |list: &[(String, String)], current: &Option<String>| {
            Choice::new(
                std::iter::once(None).chain(list.iter().map(|d| Some(d.0.clone()))).collect(),
                current,
                |v: &Option<String>| match v {
                    None => "Windows default".to_string(),
                    Some(id) => list.iter().find(|d| &d.0 == id).map_or("Unavailable device".into(), |d| d.1.clone()),
                },
            )
        };
        self.choices = Choices {
            resolution: Choice::new(vec![None, Some(2160), Some(1440), Some(1080), Some(900), Some(720)], &s.height, res_label),
            fps: Choice::new(vec![30, 60, 120, 144], &s.fps, fps_labels),
            length: Choice::new(vec![15, 30, 45, 60, 90, 120, 180, 300], &s.replay_seconds, length_label),
            bitrate: Choice::new(vec![6, 10, 15, 20, 30, 40, 50, 80], &s.bitrate_mbps, |v| format!("{v} Mbps")),
            encoder: Choice::new(std::iter::once("auto".to_string()).chain(encoders).collect(), &s.encoder, |v| {
                if v == "auto" { "Automatic (recommended)".into() } else { v.clone() }
            }),
            capture: Choice::new(vec![CaptureMode::Window, CaptureMode::Monitor], &s.capture, |v| {
                match v {
                    CaptureMode::Window => "Game window only",
                    CaptureMode::Monitor => "Entire monitor",
                }
                .into()
            }),
            system_device: device_choice(&outputs, &s.system_audio_device),
            microphone_device: device_choice(&inputs, &s.microphone_device),
        };
        let c = &self.choices;
        let w = &self.window;
        w.set_resolution_options(c.resolution.model());
        w.set_fps_options(c.fps.model());
        w.set_length_options(c.length.model());
        w.set_bitrate_options(c.bitrate.model());
        w.set_encoder_options(c.encoder.model());
        w.set_capture_options(c.capture.model());
        w.set_output_devices(c.system_device.model());
        w.set_input_devices(c.microphone_device.model());
        w.set_settings(UiSettings {
            resolution: c.resolution.index(&s.height),
            fps: c.fps.index(&s.fps),
            length: c.length.index(&s.replay_seconds),
            bitrate: c.bitrate.index(&s.bitrate_mbps),
            encoder: c.encoder.index(&s.encoder),
            capture: c.capture.index(&s.capture),
            system_audio: s.system_audio,
            system_device: c.system_device.index(&s.system_audio_device),
            microphone: s.microphone,
            microphone_device: c.microphone_device.index(&s.microphone_device),
            hotkey: s.hotkey.clone().into(),
            detect_games: s.detect_games,
            startup: s.launch_on_startup,
            notifications: s.notifications,
            clips_dir: s.clips_dir.display().to_string().into(),
        });
        let mb = s.bitrate_mbps as f64 * (s.replay_seconds + 1) as f64 / 8.0;
        w.set_buffer_hint(format!("Kept in memory while a game runs: about {mb:.0} MB.").into());
        self.quality = format!("{} / {} FPS", s.height.map_or("Native".into(), |h| format!("{h}p")), s.fps);

        // Games page: custom games first, then the built-in list.
        let mut rows = Vec::new();
        self.game_rows.clear();
        for (g, custom) in s.custom_games.iter().map(|g| (g.clone(), true)).chain(games::builtin().into_iter().map(|g| (g, false))) {
            if self.game_rows.iter().any(|(exe, _)| exe.eq_ignore_ascii_case(&g.exe)) {
                continue; // a custom entry overrides the built-in one
            }
            let enabled = !s.excluded_games.iter().any(|e| e.eq_ignore_ascii_case(&g.exe));
            let exe = match &g.title_contains {
                Some(t) => format!("{} (window title contains \"{t}\")", g.exe),
                None => g.exe.clone(),
            };
            rows.push(GameRow { name: g.name.clone().into(), exe: exe.into(), custom, enabled });
            self.game_rows.push((g.exe, custom));
        }
        w.set_games(ModelRc::new(VecModel::from(rows)));

        if self.clips_dir != s.clips_dir {
            self.clips_dir = s.clips_dir.clone();
        }
        self.refresh_stats();
    }

    /// The settings as edited in the window, on top of `base` (fields the window doesn't show).
    pub fn read_settings(&self, base: &Settings) -> Settings {
        let u = self.window.get_settings();
        let c = &self.choices;
        Settings {
            height: c.resolution.value(u.resolution).unwrap_or(base.height),
            fps: c.fps.value(u.fps).unwrap_or(base.fps),
            replay_seconds: c.length.value(u.length).unwrap_or(base.replay_seconds),
            bitrate_mbps: c.bitrate.value(u.bitrate).unwrap_or(base.bitrate_mbps),
            encoder: c.encoder.value(u.encoder).unwrap_or_else(|| base.encoder.clone()),
            capture: c.capture.value(u.capture).unwrap_or(base.capture),
            system_audio: u.system_audio,
            system_audio_device: c.system_device.value(u.system_device).unwrap_or_else(|| base.system_audio_device.clone()),
            microphone: u.microphone,
            microphone_device: c.microphone_device.value(u.microphone_device).unwrap_or_else(|| base.microphone_device.clone()),
            hotkey: u.hotkey.to_string(),
            detect_games: u.detect_games,
            launch_on_startup: u.startup,
            notifications: u.notifications,
            ..base.clone()
        }
    }
}

/// A dropdown's values and labels. The current value is added if it is not one of the presets
/// (e.g. 75 FPS set in settings.json), so loading never changes a setting.
#[derive(Default)]
struct Choice<T> {
    values: Vec<T>,
    labels: Vec<SharedString>,
}

impl<T: PartialEq + Clone> Choice<T> {
    fn new(mut values: Vec<T>, current: &T, label: impl Fn(&T) -> String) -> Self {
        if !values.contains(current) {
            values.push(current.clone());
        }
        let labels = values.iter().map(|v| label(v).into()).collect();
        Self { values, labels }
    }
    fn index(&self, v: &T) -> i32 {
        self.values.iter().position(|x| x == v).unwrap_or(0) as i32
    }
    fn value(&self, i: i32) -> Option<T> {
        self.values.get(i as usize).cloned()
    }
    fn model(&self) -> ModelRc<SharedString> {
        ModelRc::new(VecModel::from(self.labels.clone()))
    }
}

#[derive(Default)]
struct Choices {
    resolution: Choice<Option<u32>>,
    fps: Choice<u32>,
    length: Choice<u32>,
    bitrate: Choice<u32>,
    encoder: Choice<String>,
    capture: Choice<CaptureMode>,
    system_device: Choice<Option<String>>,
    microphone_device: Choice<Option<String>>,
}

/// Clips laid out in rows of `columns` cards. Only the rows on screen are built
/// (the list view is virtualized), and their thumbnails are loaded on demand.
struct Grid {
    clips: RefCell<Vec<ClipInfo>>,
    columns: Cell<usize>,
    max_rows: Option<usize>,
    thumbs: Rc<ThumbCache>,
    notify: ModelNotify,
}

impl Grid {
    fn new(thumbs: Rc<ThumbCache>, max_rows: Option<usize>) -> Self {
        Self { clips: RefCell::new(Vec::new()), columns: Cell::new(4), max_rows, thumbs, notify: ModelNotify::default() }
    }
    fn set(&self, clips: Vec<ClipInfo>) {
        *self.clips.borrow_mut() = clips;
        self.notify.reset();
    }
    fn set_columns(&self, n: usize) {
        if self.columns.replace(n) != n {
            self.notify.reset();
        }
    }
    fn changed(&self, path: &Path) {
        let row = self.clips.borrow().iter().position(|c| c.path == path).map(|i| i / self.columns.get());
        if let Some(row) = row.filter(|r| *r < self.row_count()) {
            self.notify.row_changed(row);
        }
    }
}

impl Model for Grid {
    type Data = ClipRow;
    fn row_count(&self) -> usize {
        let rows = self.clips.borrow().len().div_ceil(self.columns.get());
        self.max_rows.map_or(rows, |m| rows.min(m))
    }
    fn row_data(&self, row: usize) -> Option<ClipRow> {
        let clips = self.clips.borrow();
        let cols = self.columns.get();
        let cards: Vec<ClipData> = clips.get(row * cols..((row + 1) * cols).min(clips.len()))?.iter().map(|c| card(c, &self.thumbs)).collect();
        Some(ClipRow { clips: ModelRc::new(VecModel::from(cards)) })
    }
    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

struct ThumbCache {
    images: RefCell<HashMap<PathBuf, (Image, u64)>>,
    tick: Cell<u64>,
    /// Asked for (or failed): not requested again while the window is open.
    requested: RefCell<HashSet<PathBuf>>,
    tx: mpsc::Sender<PathBuf>,
}

impl ThumbCache {
    fn new(tx: mpsc::Sender<PathBuf>) -> Self {
        Self { images: RefCell::default(), tick: Cell::new(0), requested: RefCell::default(), tx }
    }
    fn get(&self, path: &Path) -> Image {
        self.tick.set(self.tick.get() + 1);
        if let Some(e) = self.images.borrow_mut().get_mut(path) {
            e.1 = self.tick.get();
            return e.0.clone();
        }
        if self.requested.borrow_mut().insert(path.to_path_buf()) {
            let _ = self.tx.send(path.to_path_buf());
        }
        Image::default()
    }
    fn insert(&self, path: PathBuf, image: Image) {
        let mut images = self.images.borrow_mut();
        self.requested.borrow_mut().remove(&path);
        images.insert(path, (image, self.tick.get()));
        if images.len() > THUMB_CACHE
            && let Some(oldest) = images.iter().min_by_key(|(_, (_, t))| *t).map(|(p, _)| p.clone())
        {
            images.remove(&oldest);
            // Evicted thumbnails may be requested again when they scroll back into view.
            self.requested.borrow_mut().remove(&oldest);
        }
    }
}

/// Thumbnail thread: asks Windows for the file's thumbnail (the same one Explorer
/// shows, from the system thumbnail cache). Ends when the window is dropped.
fn spawn_thumbnailer() -> mpsc::Sender<PathBuf> {
    let (tx, rx) = mpsc::channel::<PathBuf>();
    std::thread::Builder::new()
        .name("thumbnails".into())
        .spawn(move || {
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            while let Ok(path) = rx.recv() {
                let pixels = shell_thumbnail(&path);
                let _ = slint::invoke_from_event_loop(move || with_ui(move |ui| ui.on_thumbnail(path, pixels)));
            }
        })
        .expect("spawn thumbnail thread");
    tx
}

fn shell_thumbnail(path: &Path) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    unsafe {
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None).ok()?;
        let size = windows::Win32::Foundation::SIZE { cx: THUMB_SIZE.0, cy: THUMB_SIZE.1 };
        let bitmap: HBITMAP = factory.GetImage(size, SIIGBF_THUMBNAILONLY).ok()?;
        let mut bm = BITMAP::default();
        let ok = GetObjectW(bitmap.into(), size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as _)) != 0;
        let (w, h) = (bm.bmWidth, bm.bmHeight);
        let mut result = None;
        if ok && w > 0 && h > 0 {
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w as u32, h as u32);
            let dc = GetDC(None);
            let lines = GetDIBits(dc, bitmap, 0, h as u32, Some(buf.make_mut_bytes().as_mut_ptr() as _), &mut info, DIB_RGB_COLORS);
            ReleaseDC(None, dc);
            if lines == h {
                // BGRA → RGBA; video frames are opaque.
                for px in buf.make_mut_slice() {
                    std::mem::swap(&mut px.r, &mut px.b);
                    px.a = 255;
                }
                result = Some(buf);
            }
        }
        let _ = DeleteObject(bitmap.into());
        result
    }
}

fn card(c: &ClipInfo, thumbs: &ThumbCache) -> ClipData {
    ClipData {
        path: c.path.to_string_lossy().as_ref().into(),
        title: title(c).into(),
        subtitle: format!("{} · {}", ago(c.created), size(c.size)).into(),
        duration: clock(c.duration.round() as u64).into(),
        thumb: thumbs.get(&c.path),
    }
}

fn game_label(game: &str) -> &str {
    if game.is_empty() { "Other" } else { game }
}

/// The file name, or just the game name for an unrenamed "<Game> <YYYY-MM-DD HH-MM-SS>[ (n)]" clip.
fn title(c: &ClipInfo) -> String {
    let stem = c.path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    if !c.game.is_empty()
        && let Some(rest) = stem.strip_prefix(&c.game).and_then(|r| r.strip_prefix(' '))
    {
        let b = rest.as_bytes();
        let is_stamp = b.len() >= 19 && b[..19].iter().enumerate().all(|(i, ch)| match i {
            4 | 7 | 13 | 16 => *ch == b'-',
            10 => *ch == b' ',
            _ => ch.is_ascii_digit(),
        });
        if is_stamp && (b.len() == 19 || rest[19..].starts_with(" (")) {
            return c.game.clone();
        }
    }
    stem
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn ago(created: i64) -> String {
    let s = (unix_now() - created).max(0);
    let plural = |n: i64, unit: &str| format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" });
    match s {
        0..60 => "just now".into(),
        60..3600 => plural(s / 60, "minute"),
        3600..86_400 => plural(s / 3600, "hour"),
        86_400..604_800 => plural(s / 86_400, "day"),
        _ => local_date(created),
    }
}

fn local_date(unix: i64) -> String {
    let ft = ((unix + 11_644_473_600) * 10_000_000) as u64;
    let ft = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err() {
            return String::new();
        }
    }
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{} {}, {}", MONTHS[(local.wMonth as usize).clamp(1, 12) - 1], local.wDay, local.wYear)
}

fn size(bytes: u64) -> String {
    let mb = bytes as f64 / 1_048_576.0;
    if mb >= 1024.0 { format!("{:.1} GB", mb / 1024.0) } else { format!("{mb:.1} MB") }
}

/// "0:28", "12:05" or "1:02:03".
fn clock(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// (total, free) bytes of the drive holding `dir` (or its nearest existing parent).
fn disk_space(dir: &Path) -> (u64, u64) {
    let Some(existing) = dir.ancestors().find(|p| p.exists()) else { return (0, 0) };
    let (mut free, mut total) = (0u64, 0u64);
    match unsafe { GetDiskFreeSpaceExW(&HSTRING::from(existing.as_os_str()), Some(&mut free), Some(&mut total), None) } {
        Ok(()) => (total, free),
        Err(_) => (0, 0),
    }
}

/// Maps a key press from the window to a hotkey string such as "Ctrl+Shift+F8".
fn hotkey_for_key(text: &str, ctrl: bool, alt: bool, shift: bool, win: bool) -> String {
    use slint::platform::Key;
    let mut chars = text.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else { return String::new() };
    let fkeys = [
        Key::F1, Key::F2, Key::F3, Key::F4, Key::F5, Key::F6, Key::F7, Key::F8, Key::F9, Key::F10, Key::F11, Key::F12,
        Key::F13, Key::F14, Key::F15, Key::F16, Key::F17, Key::F18, Key::F19, Key::F20, Key::F21, Key::F22, Key::F23, Key::F24,
    ];
    let named = [(Key::Insert, "Insert"), (Key::Delete, "Delete"), (Key::Home, "Home"), (Key::End, "End"), (Key::PageUp, "PageUp"), (Key::PageDown, "PageDown"), (Key::Pause, "Pause")];
    let key = if let Some(i) = fkeys.iter().position(|k| char::from(*k) == c) {
        format!("F{}", i + 1)
    } else if let Some((_, name)) = named.iter().find(|(k, _)| char::from(*k) == c) {
        name.to_string()
    } else if c.is_ascii_alphanumeric() {
        c.to_ascii_uppercase().to_string()
    } else if ctrl && (1..=26).contains(&(c as u32)) {
        // Ctrl+letter may arrive as a control character.
        ((b'A' + c as u8 - 1) as char).to_string()
    } else {
        return String::new();
    };
    // Letters and digits alone would be typed constantly; require a modifier (F-keys and named keys are fine alone).
    if key.len() == 1 && !(ctrl || alt || win) {
        return String::new();
    }
    let mut parts = Vec::new();
    if ctrl {
        parts.push("Ctrl");
    }
    if alt {
        parts.push("Alt");
    }
    if shift {
        parts.push("Shift");
    }
    if win {
        parts.push("Win");
    }
    parts.push(&key);
    let s = parts.join("+");
    if crate::hotkey::parse(&s).is_some() { s } else { String::new() }
}

pub fn hwnd(window: &MainWindow) -> Option<HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window().window_handle().window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as _)),
        _ => None,
    }
}

fn shell_open(path: &Path) {
    unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(path.as_os_str()), None, None, SW_SHOWNORMAL) };
}

/// The program's description from its version info, e.g. "Counter-Strike 2".
fn file_description(exe: &Path) -> Option<String> {
    unsafe {
        let item: IShellItem2 = SHCreateItemFromParsingName(&HSTRING::from(exe.as_os_str()), None).ok()?;
        let s = item.GetString(&PKEY_FileDescription).ok()?;
        let text = s.to_string().ok();
        CoTaskMemFree(Some(s.0 as _));
        text.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
    }
}

/// Shows a file (".exe") or folder picker on its own thread, so the window keeps
/// running; `done` runs on the UI thread with the chosen path.
fn pick_path(owner: isize, folder: bool, done: impl FnOnce(PathBuf) + Send + 'static) {
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = (|| -> windows::core::Result<PathBuf> {
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            if folder {
                dialog.SetOptions(dialog.GetOptions()? | FOS_PICKFOLDERS)?;
                dialog.SetTitle(w!("Choose the clips folder"))?;
            } else {
                dialog.SetFileTypes(&[COMDLG_FILTERSPEC { pszName: w!("Programs"), pszSpec: w!("*.exe") }])?;
                dialog.SetTitle(w!("Choose the game's .exe"))?;
            }
            dialog.Show(Some(HWND(owner as _)))?;
            let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = name.to_string();
            CoTaskMemFree(Some(name.0 as _));
            Ok(PathBuf::from(path?))
        })();
        if let Ok(path) = result {
            let _ = slint::invoke_from_event_loop(move || done(path));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(path: &str, game: &str) -> ClipInfo {
        ClipInfo { path: path.into(), game: game.into(), created: 0, size: 0, duration: 0.0, width: 0, height: 0 }
    }

    #[test]
    fn titles_and_formatting() {
        assert_eq!(title(&clip(r"C:\c\Valorant\Valorant 2026-12-03 17-51-27.mp4", "Valorant")), "Valorant");
        assert_eq!(title(&clip(r"C:\c\Valorant\Valorant 2026-12-03 17-51-27 (2).mp4", "Valorant")), "Valorant");
        assert_eq!(title(&clip(r"C:\c\Valorant\Valorant ace clutch.mp4", "Valorant")), "Valorant ace clutch");
        assert_eq!(title(&clip(r"C:\c\loose.mp4", "")), "loose");
        assert_eq!((clock(28), clock(725), clock(3723)), ("0:28".into(), "12:05".into(), "1:02:03".into()));
        assert_eq!(size(97_000_000), "92.5 MB");
    }

    #[test]
    fn hotkeys_from_key_presses() {
        let f8 = char::from(slint::platform::Key::F8).to_string();
        assert_eq!(hotkey_for_key(&f8, false, false, false, false), "F8");
        assert_eq!(hotkey_for_key(&f8, true, false, true, false), "Ctrl+Shift+F8");
        assert_eq!(hotkey_for_key("s", false, true, false, false), "Alt+S");
        assert_eq!(hotkey_for_key("\u{13}", true, false, false, false), "Ctrl+S");
        assert_eq!(hotkey_for_key("s", false, false, false, false), "", "a plain letter is not a hotkey");
        assert_eq!(hotkey_for_key("!", false, false, true, false), "");
    }
}
