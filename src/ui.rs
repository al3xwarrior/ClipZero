//! Main window (Slint). It is created when opened and dropped when closed, so a
//! closed window costs no memory or rendering. The app ([`crate::app`]) owns it
//! and pushes state in; window callbacks reach the app through
//! [`crate::app::with_app`].

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use slint::{ComponentHandle, Image, Model, ModelNotify, ModelRc, ModelTracker, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel};

use crate::{
    cloud::{
        self, gdrive,
        s3::S3,
        secret,
        uploads::{self, Job, State, provider_name},
    },
    mux::Codec,
    player::{self, Player},
    share,
    settings::{Provider, ProviderKind},
};
use windows::{
    Win32::{
        Foundation::{FILETIME, HWND, POINT, SYSTEMTIME},
        Graphics::{
            Dwm::{DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
            Gdi::{BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits, GetObjectW, HBITMAP, ReleaseDC, ScreenToClient},
        },
        Storage::{EnhancedStorage::PKEY_FileDescription, FileSystem::GetDiskFreeSpaceExW},
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, IDataObject},
            Ole::{DROPEFFECT_COPY, DROPEFFECT_LINK, OleInitialize},
            Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
        },
        UI::{
            Shell::{
                BHID_DataObject, Common::{COMDLG_FILTERSPEC, ITEMIDLIST}, FOS_PICKFOLDERS, ILCreateFromPathW, ILFree, SHCreateShellItemArrayFromIDLists, SHDoDragDrop, FileOpenDialog, FileSaveDialog, IFileOpenDialog, IFileSaveDialog, IShellItem2, IShellItemImageFactory, SHCreateItemFromParsingName,
                SIGDN_FILESYSPATH, SIIGBF, SIIGBF_ICONONLY, SIIGBF_THUMBNAILONLY, ShellExecuteW,
            },
            WindowsAndMessaging::{GetCursorPos, SW_SHOWNORMAL, SetForegroundWindow},
        },
    },
    core::{BOOL, HSTRING, w},
};

use crate::{
    app::{with_app, with_ui},
    audio, encoder,
    games::{self, Game},
    import,
    library::{self, ClipInfo, Command, Library, Update},
    log,
    settings::{CaptureMode, Settings, app_dir},
};

slint::include_modules!();

/// Decoded thumbnails kept in memory (about 350 KB each), least recently used dropped first.
const THUMB_CACHE: usize = 120;
/// Requested thumbnail size (fits a card on a 150% display).
const THUMB_SIZE: (i32, i32) = (400, 225);
/// Requested game icon size.
const ICON_SIZE: i32 = 64;
/// Frames in the editor's trim strip.
const STRIP_FRAMES: usize = 10;
/// Frames in a card's hover preview, and how many clips' previews are kept.
const PREVIEW_FRAMES: usize = 8;
const PREVIEW_CACHE: usize = 8;
const PAGE_PLAYER: i32 = 5;
/// Storage cleanup choices, as the Storage page lists them (0 = off).
const CLEANUP_GB: [u32; 6] = [0, 10, 25, 50, 100, 250];
const CLEANUP_DAYS: [u32; 5] = [0, 7, 14, 30, 90];

pub struct Ui {
    pub window: MainWindow,
    library: Library,
    all: Vec<ClipInfo>,
    game_names: Vec<String>,
    library_grid: Rc<Grid>,
    thumbs: Rc<ThumbCache>,
    games_model: Rc<VecModel<GameRow>>,
    choices: Choices,
    /// (exe, custom) for each row of the Games page.
    game_rows: Vec<(String, bool)>,
    clips_dir: PathBuf,
    quality: String,
    recording_since: Rc<Cell<Option<Instant>>>,
    clock: Timer,
    toast_timer: Timer,
    player: Option<Player>,
    player_path: PathBuf,
    /// Events from a player that was already replaced are ignored.
    player_gen: u64,
    /// Set to stop a Google sign-in that is waiting for the browser.
    sign_in_cancel: Arc<AtomicBool>,
    light: bool,
    /// The accent the window icon was last tinted with.
    icon_accent: Option<u32>,
    /// The clip in the Compress & Share dialog, while it is open.
    share: Option<ShareCtx>,
    /// The last deleted clips, while their delete can be undone (Ctrl+Z or the toast's Undo).
    pending_delete: Vec<PathBuf>,
    /// Where a Shift-click selection starts: the last clip clicked with Ctrl or the check mark.
    anchor: Option<PathBuf>,
    delete_timer: Timer,
    /// Executables of the programs listed by "Add game", and a window of each.
    process_paths: Vec<PathBuf>,
    process_windows: Vec<isize>,
    processes: Rc<VecModel<ProcessRow>>,
    /// Clips found in other clipping apps, one entry per app, as the import dialog lists them.
    imports: Vec<import::Found>,
    import_rows: Rc<VecModel<ImportRow>>,
    /// Ctrl +/-: the zoom, on top of the monitor's scale.
    zoom: f32,
    /// Stops the running microphone test.
    mic_test_stop: Option<Arc<AtomicBool>>,
    /// The microphone volume the test applies, so its bar shows what a recording gets.
    pub(crate) mic_volume: audio::Volume,
    /// Keeps Clock.now current, for "5 minutes ago" on the cards.
    now_timer: Timer,
    /// Ends the highlight of a just-saved clip.
    fresh_timer: Timer,
    preview: Preview,
}

/// Hover preview on the clip cards: frames from across the hovered clip, flipped through.
#[derive(Default)]
struct Preview {
    /// The hovered clip.
    path: Option<PathBuf>,
    /// A short wait first, so sweeping the pointer across cards decodes nothing.
    delay: Timer,
    flip: Timer,
    /// The clip being decoded (one at a time).
    loading: Option<PathBuf>,
    /// Recently previewed clips, newest last.
    cache: Vec<(PathBuf, Rc<[Image]>)>,
}

impl Drop for Ui {
    fn drop(&mut self) {
        // The library thread finishes its queue before it ends.
        for p in std::mem::take(&mut self.pending_delete) {
            self.library.send(Command::FinishDelete(p));
        }
        self.mic_test(None);
    }
}

/// Adds a game by its executable (from "Add game") and says so. With `record`, one of its
/// windows, it is recorded at once instead of the current game (the Home page's recording pill).
/// Looks for other clipping apps' clips on a worker thread and offers to move them over.
/// `asked`: from Settings, so it also lists apps the user said not to ask about, and says when there are none.
pub fn look_for_imports(settings: &Settings, asked: bool) {
    let dir = settings.clips_dir.clone();
    let never = if asked { Vec::new() } else { settings.import_never.clone() };
    std::thread::spawn(move || {
        let found: Vec<_> = import::find(&dir).into_iter().filter(|f| !never.contains(&f.app)).collect();
        let _ = slint::invoke_from_event_loop(move || with_ui(move |ui| ui.show_imports(found, asked, false)));
    });
}

fn add_custom_game(path: PathBuf, record: Option<isize>) {
    let Some(exe) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else { return };
    let name = file_description(&path).unwrap_or_else(|| path.file_stem().unwrap_or_default().to_string_lossy().into_owned());
    with_app(move |a| {
        a.update_settings(|s| {
            s.custom_games.retain(|g| !g.exe.eq_ignore_ascii_case(&exe));
            s.excluded_games.retain(|e| !e.eq_ignore_ascii_case(&exe));
            s.custom_games.push(Game { name: name.clone(), exe, title_contains: None });
            s.game_paths.insert(name.clone(), path);
        });
        let recording = record.is_some_and(|h| a.record_window(HWND(h as _)));
        if let Some(ui) = &a.ui {
            ui.toast(&if recording {
                format!("Recording {name} now. It was added to your games.")
            } else {
                format!("{name} added. It is recorded whenever it is in front.")
            });
        }
    });
}

impl Ui {
    pub fn new(settings: &Settings) -> Result<Self, slint::PlatformError> {
        let window = MainWindow::new()?;
        window.set_version(env!("CARGO_PKG_VERSION").into());
        let accents: Vec<slint::Color> = crate::app::ACCENTS.iter().map(|c| { let [_, r, g, b] = c.to_be_bytes(); slint::Color::from_rgb_u8(r, g, b) }).collect();
        window.global::<Theme>().set_accents(ModelRc::new(VecModel::from(accents)));

        let thumbs = Rc::new(ThumbCache::new(spawn_thumbnailer()));
        let library_grid = Rc::new(Grid::new(thumbs.clone()));
        window.set_library_rows(ModelRc::from(library_grid.clone() as Rc<dyn Model<Data = ClipRow>>));
        let games_model = Rc::new(VecModel::<GameRow>::default());
        window.set_games(ModelRc::from(games_model.clone()));

        window.on_quick_clip(|| with_app(|a| a.save_clip()));
        window.on_screenshot(|| with_app(|a| a.save_screenshot()));
        window.on_pause_toggled(|| with_app(|a| a.toggle_pause()));
        window.on_columns_changed(|n| with_ui(move |ui| ui.set_columns(n.max(1) as usize)));
        window.on_filter_changed(|| with_ui(|ui| ui.refresh_library()));
        window.on_settings_changed(|| {
            with_app(|a| {
                let Some(ui) = &a.ui else { return };
                let new = ui.read_settings(&a.settings);
                a.set_settings(new);
            })
        });
        window.on_volumes_changed(|system, microphone| with_app(move |a| a.set_volumes(system.max(0) as u32, microphone.max(0) as u32)));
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
        window.on_add_game(|| with_ui(|ui| ui.show_process_picker(false)));
        window.on_switch_game(|| with_ui(|ui| ui.show_process_picker(true)));
        window.on_process_chosen(|i| {
            with_ui(move |ui| {
                ui.window.set_process_picker(false);
                let switch = ui.window.get_process_picker_switch().then(|| ui.process_windows.get(i as usize).copied()).flatten();
                if let Some(path) = ui.process_paths.get(i as usize).cloned() {
                    add_custom_game(path, switch);
                }
            })
        });
        let weak = window.as_weak();
        window.on_browse_exe(move || {
            let owner = weak.upgrade().and_then(|w| hwnd(&w)).map_or(0, |h| h.0 as isize);
            pick_path(owner, false, "Choose the game's .exe", |path| add_custom_game(path, None));
        });
        window.on_show_telemetry(|| {
            with_app(|a| {
                let text = crate::telemetry::preview(&a.settings);
                if let Some(ui) = &a.ui {
                    ui.window.set_telemetry_preview(text.into());
                    ui.window.set_telemetry_dialog(true);
                }
            })
        });
        window.on_look_for_imports(|| with_app(|a| crate::ui::look_for_imports(&a.settings, true)));
        window.on_import_toggled(|i, on| {
            with_ui(move |ui| {
                if let Some(mut row) = ui.import_rows.row_data(i as usize) {
                    row.on = on;
                    ui.import_rows.set_row_data(i as usize, row);
                }
                ui.window.set_import_any(ui.import_rows.iter().any(|r| r.on));
            })
        });
        window.on_import_confirm(|copy| {
            with_app(move |a| {
                let Some(ui) = &mut a.ui else { return };
                let rows: Vec<ImportRow> = ui.import_rows.iter().collect();
                let clips: Vec<_> = std::mem::take(&mut ui.imports).into_iter().zip(rows).filter(|(_, r)| r.on).flat_map(|(f, _)| f.clips).collect();
                let total = clips.len();
                let verb = if copy { ("Copying", "Copied", "copied") } else { ("Moving", "Moved", "moved") };
                ui.toast(&format!("{} {total} clips into ClipZero…", verb.0));
                let dir = a.settings.clips_dir.clone();
                std::thread::spawn(move || {
                    let moved = import::move_clips(&clips, &dir, copy);
                    let _ = slint::invoke_from_event_loop(move || {
                        with_ui(move |ui| {
                            ui.sync();
                            ui.toast(&if moved == total {
                                format!("{} {moved} clips into ClipZero.", verb.1)
                            } else {
                                format!("{} {moved} of {total} clips. The rest are in use or couldn't be {}, so they stayed where they were.", verb.1, verb.2)
                            });
                        })
                    });
                });
            })
        });
        window.on_import_never(|| {
            with_app(|a| {
                let apps: Vec<String> = a.ui.as_mut().map(|ui| std::mem::take(&mut ui.imports).into_iter().map(|f| f.app).collect()).unwrap_or_default();
                a.update_settings(|s| s.import_never.extend(apps));
            })
        });
        window.on_toast_action_clicked(|| with_ui(|ui| ui.undo_delete()));
        window.on_zoom(|step| {
            with_app(move |a| {
                // 50%–200% in 10% steps.
                let zoom = if step == 0 { 1.0 } else { ((a.settings.zoom * 10.0).round() + step as f32).clamp(5.0, 20.0) / 10.0 };
                a.update_settings(|s| s.zoom = zoom);
                if let Some(ui) = &a.ui {
                    ui.toast(&format!("Zoom {:.0}% (Ctrl + / Ctrl - / Ctrl 0)", zoom * 100.0));
                }
            })
        });
        window.on_mic_test(|on| with_app(move |a| {
            let device = a.settings.microphone_device.clone();
            if let Some(ui) = &mut a.ui {
                ui.mic_test(on.then_some(device));
            }
        }));
        let weak = window.as_weak();
        window.on_change_folder(move || {
            let owner = weak.upgrade().and_then(|w| hwnd(&w)).map_or(0, |h| h.0 as isize);
            pick_path(owner, true, "Choose the clips folder", |dir| with_app(move |a| a.update_settings(|s| s.clips_dir = dir)));
        });
        let weak = window.as_weak();
        window.on_import_folder(move || {
            let owner = weak.upgrade().and_then(|w| hwnd(&w)).map_or(0, |h| h.0 as isize);
            pick_path(owner, true, "Choose a folder with clips to move into ClipZero", |dir| {
                with_app(move |a| {
                    let ours = a.settings.clips_dir.clone();
                    std::thread::spawn(move || {
                        let found = import::find_in(&dir, &ours);
                        let _ = slint::invoke_from_event_loop(move || {
                            with_ui(move |ui| match found {
                                Some(f) => ui.show_imports(vec![f], true, true),
                                None => ui.toast("No clips (.mp4) were found in that folder."),
                            })
                        });
                    });
                })
            });
        });
        window.on_open_folder(|| with_app(|a| a.open_clips_folder()));
        window.on_open_logs(|| crate::app::open_in_explorer(&app_dir(), false));
        window.on_check_update(|| with_app(|a| a.check_for_update(true)));
        window.on_install_update(|| with_app(|a| a.install_update()));

        let actions = window.global::<ClipActions>();
        actions.on_play(|path| with_ui(move |ui| ui.play(PathBuf::from(path.as_str()))));
        actions.on_open(|path| shell_open(Path::new(path.as_str())));
        actions.on_upload(|path| with_app(move |a| a.upload_from_ui(Path::new(path.as_str()))));
        actions.on_show_in_folder(|path| crate::app::open_in_explorer(Path::new(path.as_str()), true));
        actions.on_rename(|path, name| with_ui(move |ui| ui.library.send(Command::Rename(path.as_str().into(), name.into()))));
        actions.on_delete(|path| with_ui(move |ui| ui.library.send(Command::Delete(path.as_str().into()))));
        actions.on_undo_delete(|| with_ui(|ui| ui.undo_delete()));
        actions.on_copy(|path| with_ui(move |ui| ui.copy_clips(&[PathBuf::from(path.as_str())])));
        actions.on_toggle_favorite(|path| {
            with_ui(move |ui| {
                let path = PathBuf::from(path.as_str());
                let on = !ui.all.iter().any(|c| c.path == path && c.favorite);
                ui.library.send(Command::Favorite(vec![path], on));
            })
        });
        actions.on_select(|path, ctrl, shift| with_ui(move |ui| ui.select(PathBuf::from(path.as_str()), ctrl, shift)));
        // Deferred: these fire from property changes and pointer moves, inside Slint's own event handling.
        actions.on_hover(|path, on| {
            let path = PathBuf::from(path.as_str());
            Timer::single_shot(Duration::ZERO, move || with_ui(move |ui| ui.hover(path, on)));
        });
        actions.on_drag(|path| {
            let path = PathBuf::from(path.as_str());
            Timer::single_shot(Duration::ZERO, move || {
                // The drag loop runs outside the app borrow: it dispatches the tray window's
                // messages (hotkey, clip saved), which need the app.
                let job = Rc::new(RefCell::new(None));
                let out = job.clone();
                with_ui(move |ui| *out.borrow_mut() = ui.drag_start(path));
                let Some((owner, paths, window)) = job.take() else { return };
                if let Err(e) = drag_files(owner, &paths) {
                    log::log(format!("drag failed: {e}"));
                }
                release_pointer(&window, owner);
            });
        });
        window.on_select_all(|| with_ui(|ui| ui.set_selection(ui.library_grid.clips.borrow().iter().map(|c| c.path.clone()).collect())));
        window.on_select_clear(|| with_ui(|ui| ui.set_selection(HashSet::new())));
        window.on_select_move(|dx, dy| with_ui(move |ui| ui.select_move(dx as isize + dy as isize * ui.library_grid.columns.get() as isize)));
        window.on_selection_delete(|| {
            with_ui(|ui| {
                for p in ui.selection() {
                    ui.library.send(Command::Delete(p));
                }
                ui.set_selection(HashSet::new());
            })
        });
        window.on_selection_copy(|| with_ui(|ui| ui.copy_clips(&ui.selection())));
        window.on_selection_favorite(|| {
            with_ui(|ui| {
                let sel = ui.selection();
                // Stars them all, unless all are starred already.
                let on = !ui.all.iter().filter(|c| sel.contains(&c.path)).all(|c| c.favorite);
                ui.library.send(Command::Favorite(sel, on));
            })
        });
        window.on_player_copy(|| with_ui(|ui| ui.player_copy()));
        window.on_player_seek_text(|t| {
            with_ui(move |ui| match parse_time(&t) {
                Some(secs) => {
                    let secs = secs.min(ui.window.get_player_duration() as f64);
                    ui.window.set_player_position(secs as f32);
                    ui.send_player(player::Command::Seek(secs));
                }
                None => ui.toast("Type a time like 1:05, 65 or 1:05.5"),
            })
        });
        actions.on_share(|path| with_app(move |a| a.open_share(PathBuf::from(path.as_str()), 0.0, 0.0, Vec::new())));
        window.on_player_share(|| {
            with_app(|a| {
                let Some(ui) = &a.ui else { return };
                let w = &ui.window;
                // The editor's selection (-1: handle not moved) and audio tracks.
                let (start, end) = (w.get_trim_start().max(0.0) as f64, w.get_trim_end() as f64);
                let tracks = w.get_player_tracks().iter().map(|t| t.on).collect();
                let path = ui.player_path.clone();
                ui.send_player(player::Command::Pause);
                a.open_share(path, start, end.max(0.0), tracks);
            })
        });
        window.on_share_changed(|| with_app(|a| a.share_estimate()));
        window.on_share_start(|copy| with_app(move |a| a.share_start(copy)));
        window.on_share_cancel(|| with_app(|a| a.share_cancel()));
        window.on_share_closed(|| with_ui(|ui| ui.share = None));

        window.on_player_stopped(|| with_ui(|ui| ui.stop_player()));
        window.on_player_toggle(|| {
            with_ui(|ui| {
                let playing = ui.window.get_player_playing();
                ui.send_player(if playing { player::Command::Pause } else { player::Command::Play });
            })
        });
        window.on_player_seek(|t| {
            with_ui(move |ui| {
                ui.window.set_player_position(t);
                ui.send_player(player::Command::Seek(t as f64));
            })
        });
        window.on_player_track(|i, on| {
            with_ui(move |ui| {
                ui.window.get_player_tracks().set_row_data(i as usize, PlayerTrack { name: track_name(i as usize, ui.window.get_player_tracks().row_count()).into(), on });
                ui.send_player(player::Command::Track(i as usize, on && !ui.window.get_player_muted()));
            })
        });
        window.on_player_mute(|muted| {
            with_ui(move |ui| {
                for (i, t) in ui.window.get_player_tracks().iter().enumerate() {
                    ui.send_player(player::Command::Track(i, t.on && !muted));
                }
            })
        });
        window.on_player_trim(|start, end, replace| with_ui(move |ui| ui.save_trim(start as f64, end as f64, replace)));
        window.on_player_open_external(|| {
            with_ui(|ui| {
                ui.send_player(player::Command::Pause);
                shell_open(&ui.player_path);
            })
        });
        window.on_player_upload(|| {
            with_app(|a| {
                let Some(path) = a.ui.as_ref().map(|ui| ui.player_path.clone()) else { return };
                a.upload_from_ui(&path);
            })
        });
        window.on_storage_shown(|| with_app(|a| a.uploads.send(uploads::Command::Refresh)));
        window.on_upload_retry(|id| with_app(move |a| a.uploads.send(uploads::Command::Retry(id as i64))));
        window.on_upload_cancel(|id| with_app(move |a| a.uploads.send(uploads::Command::Cancel(id as i64))));
        window.on_upload_link(|id| with_app(move |a| a.uploads.send(uploads::Command::CopyLink(id as i64))));
        window.on_uploads_clear(|| with_app(|a| a.uploads.send(uploads::Command::Clear)));
        window.on_provider_toggled(|id, on| {
            with_app(move |a| {
                a.update_settings(|s| s.providers.iter_mut().filter(|p| p.id == id.as_str()).for_each(|p| p.enabled = on));
                a.uploads.send(uploads::Command::Refresh);
            })
        });
        window.on_remove_provider(|id| {
            with_app(move |a| {
                a.update_settings(|s| s.providers.retain(|p| p.id != id.as_str()));
                secret::delete(&id);
                secret::delete(&format!("{id}/client"));
            })
        });
        window.on_add_provider(|drive| {
            with_ui(move |ui| {
                let form = ProviderForm {
                    id: cloud::hex(&cloud::random_bytes::<6>()).into(),
                    drive,
                    folder: "ClipZero".into(),
                    builtin_client: gdrive::BUILT_IN_CLIENT.is_some(),
                    ..Default::default()
                };
                ui.window.set_provider_form(form);
                ui.window.set_provider_dialog(true);
            })
        });
        window.on_edit_provider(|id| {
            with_app(move |a| {
                let (Some(ui), Some(p)) = (&a.ui, a.settings.providers.iter().find(|p| p.id == id.as_str())) else { return };
                ui.window.set_provider_form(ProviderForm {
                    id: p.id.as_str().into(),
                    drive: p.kind == ProviderKind::Drive,
                    editing: true,
                    endpoint: p.endpoint.as_str().into(),
                    region: p.region.as_str().into(),
                    bucket: p.bucket.as_str().into(),
                    access_key: p.access_key_id.as_str().into(),
                    has_secret: secret::get(&p.id).is_some(),
                    folder: p.folder.as_str().into(),
                    public_url: p.public_url.as_str().into(),
                    client_id: p.client_id.as_str().into(),
                    builtin_client: gdrive::BUILT_IN_CLIENT.is_some() && p.client_id.is_empty(),
                    share_links: p.share_links,
                    account: p.account.as_str().into(),
                    ..Default::default()
                });
                ui.window.set_provider_dialog(true);
            })
        });
        window.on_form_cancel(|| {
            with_ui(|ui| {
                ui.sign_in_cancel.store(true, Ordering::Relaxed);
                let f = ui.window.get_provider_form();
                if !f.editing {
                    secret::delete(&f.id);
                }
                ui.window.set_provider_dialog(false);
            })
        });
        window.on_form_test(|| {
            with_ui(|ui| {
                let f = ui.window.get_provider_form();
                let s3 = form_s3(&f);
                ui.set_form_status("", false, true);
                std::thread::spawn(move || {
                    let r = s3.and_then(|s3| s3.test(&uploads::prefix(&f.folder)).map_err(|e| e.to_string()));
                    let _ = slint::invoke_from_event_loop(move || {
                        with_ui(move |ui| match r {
                            Ok(()) => ui.set_form_status("Connected. ClipZero could write to the bucket.", false, false),
                            Err(e) => ui.set_form_status(&e, true, false),
                        })
                    });
                });
            })
        });
        window.on_form_sign_in(|| {
            with_ui(|ui| {
                let f = ui.window.get_provider_form();
                let Some((client_id, client_secret)) = form_client(&f) else {
                    return ui.set_form_status("Enter the OAuth client ID and secret first.", true, false);
                };
                let cancel = Arc::new(AtomicBool::new(false));
                ui.sign_in_cancel = cancel.clone();
                ui.set_form_status("Waiting for you to sign in in the browser…", false, true);
                std::thread::spawn(move || {
                    let ep = gdrive::Endpoints::default();
                    let r = gdrive::authorize(&client_id, &client_secret, &ep, &cloud::http::open_browser, &cancel).and_then(|refresh| {
                        let account = gdrive::Drive::new(&client_id, &client_secret, &refresh, ep).account()?;
                        secret::set(&f.id, &refresh)?;
                        Ok(account.email)
                    });
                    let _ = slint::invoke_from_event_loop(move || {
                        with_ui(move |ui| match r {
                            Ok(email) => {
                                let mut f = ui.window.get_provider_form();
                                f.account = email.as_str().into();
                                ui.window.set_provider_form(f);
                                ui.set_form_status(&format!("Signed in as {email}."), false, false);
                            }
                            Err(e) if e.is::<cloud::http::Canceled>() => {}
                            Err(e) => ui.set_form_status(&e.to_string(), true, false),
                        })
                    });
                });
            })
        });
        window.on_form_save(|| with_app(|a| a.save_provider_form()));
        window.on_player_show_in_folder(|| with_ui(|ui| crate::app::open_in_explorer(&ui.player_path, true)));
        window.on_player_delete(|| {
            with_ui(|ui| {
                let path = ui.player_path.clone();
                ui.window.set_page(ui.window.get_return_page());
                ui.library.send(Command::Delete(path));
            })
        });

        let library = Library::spawn(app_dir().join("library.db"), |update| {
            let _ = slint::invoke_from_event_loop(move || with_ui(move |ui| ui.on_library(update)));
        });
        let mut ui = Self {
            window,
            library,
            all: Vec::new(),
            game_names: Vec::new(),
            library_grid,
            thumbs,
            games_model,
            choices: Choices::default(),
            game_rows: Vec::new(),
            clips_dir: PathBuf::new(),
            quality: String::new(),
            recording_since: Rc::new(Cell::new(None)),
            clock: Timer::default(),
            toast_timer: Timer::default(),
            player: None,
            player_path: PathBuf::new(),
            player_gen: 0,
            sign_in_cancel: Arc::new(AtomicBool::new(false)),
            light: false,
            icon_accent: None,
            share: None,
            pending_delete: Vec::new(),
            anchor: None,
            delete_timer: Timer::default(),
            process_paths: Vec::new(),
            process_windows: Vec::new(),
            processes: Rc::new(VecModel::default()),
            imports: Vec::new(),
            import_rows: Rc::new(VecModel::default()),
            zoom: settings.zoom,
            mic_test_stop: None,
            mic_volume: Arc::new(AtomicU32::new(100)),
            now_timer: Timer::default(),
            fresh_timer: Timer::default(),
            preview: Preview::default(),
        };
        ui.window.global::<Clock>().set_now(unix_now() as i32);
        let weak = ui.window.as_weak();
        ui.now_timer.start(TimerMode::Repeated, Duration::from_secs(30), move || {
            if let Some(w) = weak.upgrade() {
                w.global::<Clock>().set_now(unix_now() as i32);
            }
        });
        ui.window.set_processes(ModelRc::from(ui.processes.clone()));
        ui.window.set_imports(ModelRc::from(ui.import_rows.clone()));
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
        self.title_bar();
        if let Some(h) = hwnd(&self.window) {
            // Reapplies the zoom when the window moves to a monitor with another scale.
            unsafe {
                let _ = windows::Win32::UI::Shell::SetWindowSubclass(h, Some(dpi_subclass), 1, 0);
            }
        }
        // After winit has created the window and set the monitor's scale.
        Timer::single_shot(Duration::from_millis(150), || with_ui(|ui| ui.apply_zoom()));
        if let Some(h) = hwnd(&self.window) {
            unsafe {
                let _ = SetForegroundWindow(h);
            }
        }
    }

    /// Title bar matching the window background (Windows 11; ignored elsewhere).
    fn title_bar(&self) {
        let Some(h) = hwnd(&self.window) else { return };
        unsafe {
            let dark = BOOL(!self.light as i32);
            let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as _, size_of::<BOOL>() as u32);
            // COLORREF is 0x00BBGGRR; same as Theme.bg.
            let caption: u32 = if self.light { 0x00f5_f3f3 } else { 0x0010_1010 };
            let _ = DwmSetWindowAttribute(h, DWMWA_CAPTION_COLOR, &caption as *const _ as _, 4);
        }
    }

    /// Where each game's executable is (for game icons).
    pub fn set_game_paths(&mut self, paths: &BTreeMap<String, PathBuf>) {
        if *self.thumbs.game_paths.borrow() == *paths {
            return;
        }
        *self.thumbs.game_paths.borrow_mut() = paths.clone();
        self.library_grid.refresh();
        for i in 0..self.games_model.row_count() {
            let mut row = self.games_model.row_data(i).unwrap();
            row.icon = self.thumbs.game_icon(&row.name);
            self.games_model.set_row_data(i, row);
        }
    }

    /// Rescans the clips folder in the background.
    pub fn sync(&self) {
        self.library.send(Command::Sync(self.clips_dir.clone()));
    }

    pub fn toast(&self, msg: &str) {
        self.toast_with(msg, "", Duration::from_secs(4));
    }

    /// A toast with a button (`action`, "" for none), shown for `time`.
    fn toast_with(&self, msg: &str, action: &str, time: Duration) {
        self.window.set_toast(msg.into());
        self.window.set_toast_action(action.into());
        let weak = self.window.as_weak();
        self.toast_timer.start(TimerMode::SingleShot, time, move || {
            if let Some(w) = weak.upgrade() {
                w.set_toast("".into());
                w.set_toast_action("".into());
            }
        });
    }

    /// Seconds a delete can be undone before the clip goes to the Recycle Bin.
    const UNDO_SECS: u64 = 10;

    /// A clip was deleted. Deletes within one undo window (several selected clips) are undone together.
    fn on_deleted(&mut self, path: PathBuf) {
        self.pending_delete.push(path);
        let n = self.pending_delete.len();
        let what = if n == 1 { "Clip".to_string() } else { format!("{n} clips") };
        self.toast_with(&format!("{what} moved to the Recycle Bin (Ctrl+Z to undo)"), "Undo", Duration::from_secs(Self::UNDO_SECS));
        self.delete_timer.start(TimerMode::SingleShot, Duration::from_secs(Self::UNDO_SECS), || {
            with_ui(|ui| {
                for p in std::mem::take(&mut ui.pending_delete) {
                    ui.library.send(Command::FinishDelete(p));
                }
            })
        });
    }

    /// Brings back the last deleted clips, if their delete can still be undone.
    fn undo_delete(&mut self) {
        let restored = std::mem::take(&mut self.pending_delete);
        if restored.is_empty() {
            return;
        }
        self.delete_timer.stop();
        self.toast(if restored.len() == 1 { "Clip restored" } else { "Clips restored" });
        for p in restored {
            self.library.send(Command::UndoDelete(p));
        }
    }

    /// Puts clips on the clipboard as files, ready to paste.
    fn copy_clips(&self, paths: &[PathBuf]) {
        let Some(owner) = hwnd(&self.window) else { return };
        let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        let result = share::copy_files(owner, &refs);
        if result.is_ok() {
            crate::telemetry::track("clip_copied", serde_json::json!({ "clips": paths.len() }));
        }
        match result {
            Ok(()) if paths.len() == 1 => self.toast("Clip copied. Paste it anywhere with Ctrl+V."),
            Ok(()) => self.toast(&format!("{} clips copied. Paste them anywhere with Ctrl+V.", paths.len())),
            Err(e) => self.toast(&format!("Could not copy: {}", e.message())),
        }
    }

    /// The editor's Copy: with a trim selection or a muted track, copies just that version
    /// (cut without re-encoding into a temporary folder), else the clip itself.
    fn player_copy(&self) {
        let w = &self.window;
        let (start, end) = (w.get_trim_start(), w.get_trim_end());
        let keep: Vec<bool> = w.get_player_tracks().iter().map(|t| t.on).collect();
        if start < 0.0 && end < 0.0 && keep.iter().all(|on| *on) {
            return self.copy_clips(std::slice::from_ref(&self.player_path));
        }
        let (start, end) = (start.max(0.0) as f64, if end < 0.0 { w.get_player_duration() as f64 } else { end as f64 });
        let src = self.player_path.clone();
        let dir = share::cache_dir().with_file_name("Copies");
        let dst = dir.join(format!("{} (trimmed).mp4", src.file_stem().unwrap_or_default().to_string_lossy()));
        self.toast("Preparing the selected part…");
        std::thread::spawn(move || {
            if let Ok(old) = std::fs::read_dir(&dir) {
                // An hour old: a fresh one may still be uploading from a paste into Discord.
                let stale = |e: &std::fs::DirEntry| e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age > Duration::from_secs(3600)));
                old.flatten().filter(stale).for_each(|e| drop(std::fs::remove_file(e.path())));
            }
            let result = std::fs::create_dir_all(&dir).map_err(|e| e.to_string()).and_then(|()| crate::trim::trim(&src, &dst, start, end, &keep).map_err(|e| e.to_string()));
            let _ = slint::invoke_from_event_loop(move || {
                with_ui(move |ui| match result {
                    Ok(_) => ui.copy_clips(&[dst]),
                    Err(e) => ui.toast(&format!("Could not cut the selected part: {e}")),
                })
            });
        });
    }

    /// Highlights a just-saved clip for a few seconds.
    pub fn highlight(&self, path: &Path) {
        *self.library_grid.fresh.borrow_mut() = Some(path.to_path_buf());
        self.library_grid.changed(path);
        let path = path.to_path_buf();
        self.fresh_timer.start(TimerMode::SingleShot, Duration::from_secs(5), move || {
            let path = path.clone();
            with_ui(move |ui| {
                ui.library_grid.fresh.take();
                ui.library_grid.changed(&path);
            })
        });
    }

    /// The pointer entered or left a clip card.
    fn hover(&mut self, path: PathBuf, on: bool) {
        let p = &mut self.preview;
        if !on && p.path.as_ref() != Some(&path) {
            return; // left a card after already entering the next one
        }
        p.flip.stop();
        // Screenshots have no frames to flip through.
        p.path = on.then_some(path).filter(|p| !library::is_image(p));
        if on {
            p.delay.start(TimerMode::SingleShot, Duration::from_millis(350), || with_ui(|ui| ui.start_preview()));
        } else {
            p.delay.stop();
        }
        self.window.global::<ClipActions>().set_preview_path("".into());
    }

    /// Stops the preview when its card goes away without a pointer exit (the list was rebuilt,
    /// or the clip was opened), so the timers do not run on for nothing.
    fn stop_preview(&mut self) {
        if let Some(path) = self.preview.path.clone() {
            self.hover(path, false);
        }
    }

    fn start_preview(&mut self) {
        let Some(path) = self.preview.path.clone() else { return };
        if let Some((_, frames)) = self.preview.cache.iter().find(|(p, _)| *p == path) {
            return self.show_preview(&path, frames.clone());
        }
        if self.preview.loading.is_some() {
            return; // picked up when that one finishes
        }
        self.preview.loading = Some(path.clone());
        std::thread::spawn(move || {
            let frames = player::filmstrip(&path, PREVIEW_FRAMES, 180).unwrap_or_default();
            let _ = slint::invoke_from_event_loop(move || {
                with_ui(move |ui| {
                    ui.preview.loading = None;
                    // Kept even when empty (an unreadable clip), so it is not decoded again and again.
                    ui.preview.cache.push((path, frames.into_iter().map(Image::from_rgb8).collect()));
                    if ui.preview.cache.len() > PREVIEW_CACHE {
                        ui.preview.cache.remove(0);
                    }
                    ui.start_preview(); // whichever clip is hovered now
                })
            });
        });
    }

    fn show_preview(&self, path: &Path, frames: Rc<[Image]>) {
        let Some(first) = frames.first() else { return };
        let actions = self.window.global::<ClipActions>();
        actions.set_preview_frame(first.clone());
        actions.set_preview_path(path.to_string_lossy().as_ref().into());
        let (weak, i) = (self.window.as_weak(), Cell::new(0));
        self.preview.flip.start(TimerMode::Repeated, Duration::from_millis(450), move || {
            i.set((i.get() + 1) % frames.len());
            if let Some(w) = weak.upgrade() {
                w.global::<ClipActions>().set_preview_frame(frames[i.get()].clone());
            }
        });
    }

    /// A card was dragged: what to drag out of the window (its file, or the whole selection if
    /// the card is in it), to drop into Discord, Explorer or a chat.
    fn drag_start(&mut self, path: PathBuf) -> Option<(HWND, Vec<PathBuf>, MainWindow)> {
        self.hover(path.clone(), false);
        let owner = hwnd(&self.window)?;
        let selection = self.selection();
        let paths = if selection.contains(&path) { selection } else { vec![path] };
        Some((owner, paths, self.window.clone_strong()))
    }

    /// The selected clips, in the order shown.
    fn selection(&self) -> Vec<PathBuf> {
        let sel = self.library_grid.selected.borrow();
        self.library_grid.clips.borrow().iter().filter(|c| sel.contains(&c.path)).map(|c| c.path.clone()).collect()
    }

    /// Replaces the selection and updates the cards and the selection bar.
    fn set_selection(&self, new: HashSet<PathBuf>) {
        let old = self.library_grid.selected.replace(new);
        let sel = self.library_grid.selected.borrow();
        let changed: Vec<&PathBuf> = old.symmetric_difference(&sel).collect();
        // Ctrl+A on a big library: one reset beats a row notification per card.
        if changed.len() > 16 {
            self.library_grid.refresh();
        } else {
            changed.into_iter().for_each(|p| self.library_grid.changed(p));
        }
        let w = &self.window;
        w.set_selected_count(sel.len() as i32);
        let one = (sel.len() == 1).then(|| self.library_grid.clips.borrow().iter().find(|c| sel.contains(&c.path)).map(|c| card(c, &self.thumbs, true, false))).flatten();
        w.set_selected_one(one.unwrap_or_default());
    }

    /// A Ctrl-click (toggle) or Shift-click (range from the anchor) on a clip.
    fn select(&mut self, path: PathBuf, ctrl: bool, shift: bool) {
        let mut sel = self.library_grid.selected.borrow().clone();
        let view: Vec<PathBuf> = self.library_grid.clips.borrow().iter().map(|c| c.path.clone()).collect();
        let pos = |p: &PathBuf| view.iter().position(|v| v == p);
        match self.anchor.as_ref().and_then(pos).zip(pos(&path)) {
            Some((a, b)) if shift => sel.extend(view[a.min(b)..=a.max(b)].iter().cloned()),
            _ if ctrl || shift => {
                if !sel.remove(&path) {
                    sel.insert(path.clone());
                }
                self.anchor = Some(path);
            }
            _ => {}
        }
        self.set_selection(sel);
        self.window.invoke_focus_shortcuts();
    }

    /// Arrow keys: moves a single selection `by` places (starting at the first clip).
    fn select_move(&mut self, by: isize) {
        let view: Vec<PathBuf> = self.library_grid.clips.borrow().iter().map(|c| c.path.clone()).collect();
        if view.is_empty() {
            return;
        }
        let current = self.anchor.as_ref().and_then(|a| view.iter().position(|v| v == a)).filter(|_| !self.library_grid.selected.borrow().is_empty());
        let next = current.map_or(0, |i| (i as isize + by).clamp(0, view.len() as isize - 1) as usize);
        self.anchor = Some(view[next].clone());
        self.set_selection([view[next].clone()].into());
    }

    /// The import dialog for clips found in other apps (see [`look_for_imports`]).
    fn show_imports(&mut self, found: Vec<import::Found>, asked: bool, folder: bool) {
        if found.is_empty() {
            if asked {
                self.toast("No clips from other apps were found.");
            }
            return;
        }
        let rows: Vec<ImportRow> = found
            .iter()
            .map(|f| {
                let games = f.clips.iter().map(|(_, g)| g.to_lowercase()).collect::<std::collections::HashSet<_>>().len();
                let n = f.clips.len();
                let detail = format!("{n} clip{} · {} · {games} game{}", if n == 1 { "" } else { "s" }, size(f.bytes), if games == 1 { "" } else { "s" });
                ImportRow { app: f.app.as_str().into(), detail: detail.into(), on: true }
            })
            .collect();
        self.imports = found;
        self.import_rows.set_vec(rows);
        self.window.set_import_any(true);
        self.window.set_import_folder_chosen(folder);
        self.window.set_import_dialog(true);
    }

    /// Lists running programs for "Add game", or (`switch`) to record one instead of the current game.
    fn show_process_picker(&mut self, switch: bool) {
        let list = games::running_windows();
        let rows: Vec<ProcessRow> = list
            .iter()
            .map(|(title, exe, _)| {
                let name = file_description(exe).unwrap_or_else(|| exe.file_stem().unwrap_or_default().to_string_lossy().into_owned());
                let file = exe.file_name().unwrap_or_default().to_string_lossy();
                let detail = if *title == name { file.into_owned() } else { format!("{title} · {file}") };
                ProcessRow { icon: self.thumbs.get(exe), initial: initial(&name).into(), name: name.into(), detail: detail.into() }
            })
            .collect();
        (self.process_paths, self.process_windows) = list.into_iter().map(|(_, exe, hwnd)| (exe, hwnd)).unzip();
        self.processes.set_vec(rows);
        self.window.set_process_picker_switch(switch);
        self.window.set_process_picker(true);
    }

    /// Starts (`Some(device)`) or stops (`None`) the microphone test in Settings.
    pub fn mic_test(&mut self, device: Option<Option<String>>) {
        if let Some(stop) = self.mic_test_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.window.set_mic_level(0.0);
        self.window.set_mic_test_error("".into());
        let Some(device) = device else { return };
        let stop = Arc::new(AtomicBool::new(false));
        self.mic_test_stop = Some(stop.clone());
        let weak = self.window.as_weak();
        let volume = self.mic_volume.clone();
        std::thread::spawn(move || {
            let w = weak.clone();
            let s = stop.clone();
            let result = audio::meter(device, volume, stop, move |level| {
                let w = w.clone();
                let s = s.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = w.upgrade().filter(|_| !s.load(Ordering::Relaxed)) {
                        // Falls back slowly, like a level meter.
                        w.set_mic_level(level.max(w.get_mic_level() * 0.7));
                    }
                });
            });
            if let Err(e) = result {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak.upgrade() {
                        w.set_mic_test_error(e.into());
                    }
                });
            }
        });
    }

    /// Applies the zoom (Ctrl +/-) by scaling the window's scale factor.
    pub fn set_zoom(&mut self, zoom: f32) {
        self.zoom = zoom;
        self.apply_zoom();
    }

    fn apply_zoom(&self) {
        use slint::platform::WindowEvent;
        let w = self.window.window();
        // The window exists (and has its real size) only some time after show().
        let Some(h) = hwnd(&self.window).filter(|_| w.is_visible()) else { return };
        let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(h) };
        if dpi == 0 {
            return;
        }
        let sf = dpi as f32 / 96.0 * self.zoom;
        if (w.scale_factor() - sf).abs() < 0.001 {
            return;
        }
        let size = w.size();
        w.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: sf });
        w.dispatch_event(WindowEvent::Resized { size: size.to_logical(sf) });
        w.request_redraw();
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
            Update::Deleted(path) => self.on_deleted(path),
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
                self.refresh_library();
                self.refresh_stats();
            }
        }
    }

    /// Opens `path` on the player page and starts playing.
    fn play(&mut self, path: PathBuf) {
        self.stop_preview();
        let w = &self.window;
        if w.get_page() != PAGE_PLAYER {
            w.set_return_page(w.get_page());
        }
        let info = self.all.iter().find(|c| c.path == path);
        let file = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let image = library::is_image(&path);
        let mut details = vec![];
        match info {
            Some(c) if image => {
                w.set_player_title(title(c).into());
                w.set_player_subtitle(format!("Screenshot · {} · {}", local_date(c.created), size(c.size)).into());
                details.push(("Game", game_label(&c.game).to_string()));
                details.push(("Taken", format!("{}, {}", local_date(c.created), local_time(c.created))));
                details.push(("Resolution", format!("{} × {}", c.width, c.height)));
                details.push(("Size", size(c.size)));
            }
            Some(c) => {
                w.set_player_title(title(c).into());
                w.set_player_subtitle(format!("{} · {} · {}", local_date(c.created), clock(c.duration.round() as u64), size(c.size)).into());
                details.push(("Game", game_label(&c.game).to_string()));
                details.push(("Recorded", format!("{}, {}", local_date(c.created), local_time(c.created))));
                details.push(("Length", clock(c.duration.round() as u64)));
                details.push(("Resolution", format!("{} × {}", c.width, c.height)));
                details.push(("Size", size(c.size)));
            }
            None => {
                w.set_player_title(path.file_stem().unwrap_or_default().to_string_lossy().as_ref().into());
                w.set_player_subtitle("".into());
            }
        }
        details.push(("File", file));
        let details: Vec<Detail> = details.into_iter().map(|(label, value)| Detail { label: label.into(), value: value.into() }).collect();
        w.set_player_details(ModelRc::new(VecModel::from(details)));
        w.set_player_tracks(ModelRc::new(VecModel::<PlayerTrack>::default()));
        w.set_player_frame(Image::default());
        w.set_player_strip(ModelRc::default());
        w.set_player_muted(false);
        w.set_player_error("".into());
        w.set_player_position(0.0);
        w.set_player_duration(info.map_or(0.0, |c| c.duration as f32));
        w.set_player_playing(true);
        w.set_player_saving(false);
        w.set_trim_start(-1.0);
        w.set_trim_end(-1.0);
        w.set_player_image(image);
        w.set_page(PAGE_PLAYER);

        self.player_gen += 1;
        let gen_ = self.player_gen;
        self.player = None; // stops the previous clip
        if image {
            w.set_player_playing(false);
            match Image::load_from_path(&path) {
                Ok(img) => w.set_player_frame(img),
                Err(_) => w.set_player_error("the file can't be read".into()),
            }
            self.player_path = path;
            return;
        }
        self.player = Some(Player::open(path.clone(), move |e| {
            let _ = slint::invoke_from_event_loop(move || with_ui(move |ui| ui.on_player(gen_, e)));
        }));
        // Frames for the trim strip, decoded separately so playback starts at once.
        let strip_path = path.clone();
        std::thread::spawn(move || {
            let frames = player::filmstrip(&strip_path, STRIP_FRAMES, 90).unwrap_or_default();
            let _ = slint::invoke_from_event_loop(move || {
                with_ui(move |ui| {
                    if ui.player_gen == gen_ {
                        let images: Vec<Image> = frames.into_iter().map(Image::from_rgb8).collect();
                        ui.window.set_player_strip(ModelRc::new(VecModel::from(images)));
                    }
                })
            });
        });
        self.player_path = path;
    }

    fn on_player(&mut self, gen_: u64, event: player::Event) {
        if gen_ != self.player_gen {
            return;
        }
        let w = &self.window;
        match event {
            player::Event::Opened { duration, tracks, width, height, fps } => {
                w.set_player_fps(fps as f32);
                crate::log::debug(format_args!("player: {} ({duration:.1} s, {tracks} audio tracks, shown at {width}x{height})", self.player_path.display()));
                w.set_player_duration(w.get_player_duration().max(duration as f32));
                let rows: Vec<PlayerTrack> = (0..tracks).map(|i| PlayerTrack { name: track_name(i, tracks).into(), on: true }).collect();
                w.set_player_tracks(ModelRc::new(VecModel::from(rows)));
            }
            player::Event::Frame => {
                if let Some(player) = &self.player
                    && let Some(frame) = player.take_frame()
                {
                    let old = w.get_player_frame();
                    w.set_player_frame(Image::from_rgb8(frame));
                    // The frame just replaced goes back to the player to decode into.
                    if let Some(buffer) = old.to_rgb8() {
                        drop(old);
                        player.recycle(buffer);
                    }
                }
            }
            player::Event::Position { secs, playing } => {
                w.set_player_position(secs as f32);
                w.set_player_playing(playing);
            }
            player::Event::Error(e) => {
                w.set_player_error(e.into());
                w.set_player_playing(false);
            }
        }
    }

    fn send_player(&self, c: player::Command) {
        if let Some(p) = &self.player {
            p.send(c);
        }
    }

    fn stop_player(&mut self) {
        if self.player.take().is_some() {
            self.player_gen += 1;
            self.window.set_player_frame(Image::default());
        }
    }

    /// Writes the kept range and audio tracks to "<name> (trimmed).mp4" next to the clip on a
    /// worker thread. With `replace`, that file then takes the clip's place and the original
    /// goes to the Recycle Bin.
    fn save_trim(&mut self, start: f64, end: f64, replace: bool) {
        let src = self.player_path.clone();
        let dst = crate::trim::trimmed_name(&src);
        let keep: Vec<bool> = self.window.get_player_tracks().iter().map(|t| t.on).collect();
        self.window.set_player_saving(true);
        std::thread::spawn(move || {
            let result = crate::trim::trim(&src, &dst, start, end, &keep).map_err(|e| e.to_string());
            let _ = slint::invoke_from_event_loop(move || {
                with_ui(move |ui| {
                    ui.window.set_player_saving(false);
                    match result {
                        Ok(secs) if replace => match ui.replace_clip(&src, &dst) {
                            Ok(()) => {
                                ui.toast(&format!("Trimmed to {}. The original is in the Recycle Bin.", clock(secs.round() as u64)));
                                ui.sync();
                                if ui.window.get_page() == PAGE_PLAYER {
                                    ui.play(src);
                                }
                            }
                            Err(e) => {
                                let name = dst.file_name().unwrap_or_default().to_string_lossy();
                                ui.toast(&format!("Saved as {name}, but could not replace the clip: {e}"));
                                ui.sync();
                            }
                        },
                        Ok(secs) => {
                            let name = dst.file_name().unwrap_or_default().to_string_lossy();
                            ui.toast(&format!("Saved {name} ({})", clock(secs.round() as u64)));
                            ui.sync();
                        }
                        Err(e) => ui.toast(&format!("Trimming failed: {e}")),
                    }
                })
            });
        });
    }

    /// Moves `src` to the Recycle Bin and renames `trimmed` to its name, keeping its creation date.
    fn replace_clip(&mut self, src: &Path, trimmed: &Path) -> Result<(), String> {
        use std::os::windows::fs::FileTimesExt;
        let created = std::fs::metadata(src).and_then(|m| m.created()).map_err(|e| e.to_string())?;
        self.stop_player(); // releases the file
        crate::library::recycle(src)?;
        std::fs::rename(trimmed, src).map_err(|e| e.to_string())?;
        // Best effort: the clip keeps its place in the list (sorted by creation date).
        if let Ok(f) = std::fs::File::options().write(true).open(src) {
            let _ = f.set_times(std::fs::FileTimes::new().set_created(created));
        }
        Ok(())
    }

    fn set_form_status(&self, text: &str, error: bool, busy: bool) {
        let mut f = self.window.get_provider_form();
        f.status = text.into();
        f.error = error;
        f.busy = busy;
        self.window.set_provider_form(f);
    }

    /// Shows providers, upload settings hint and the upload queue on the Storage page.
    /// Settings › About: `version` is the newer version, if any.
    pub fn show_update(&self, version: Option<&str>, notes: &str, status: &str, busy: bool) {
        let w = &self.window;
        w.set_update_version(version.unwrap_or_default().into());
        w.set_update_notes(notes.into());
        w.set_update_status(status.into());
        w.set_update_busy(busy);
        w.set_update_installs(crate::update::installed());
    }

    pub fn show_uploads(&self, settings: &Settings, jobs: &[Job], usage: &HashMap<String, Result<u64, String>>, waiting: bool) {
        let providers: Vec<ProviderRow> = settings
            .providers
            .iter()
            .map(|p| {
                let detail = match (p.enabled, usage.get(&p.id)) {
                    (false, _) => "Off: new uploads skip this provider".to_string(),
                    (true, Some(Ok(bytes))) if p.kind == ProviderKind::S3 => format!("Connected · {} in {}", size(*bytes), uploads::prefix(&p.folder).trim_end_matches('/')),
                    (true, Some(Ok(bytes))) => format!("Connected · {} used", size(*bytes)),
                    (true, Some(Err(e))) => format!("Error: {e}"),
                    (true, None) => "Connected".to_string(),
                };
                ProviderRow { id: p.id.as_str().into(), name: provider_name(p).into(), detail: detail.into(), drive: p.kind == ProviderKind::Drive, enabled: p.enabled }
            })
            .collect();
        self.window.set_providers(ModelRc::new(VecModel::from(providers)));
        let rows: Vec<UploadRow> = jobs
            .iter()
            .map(|j| {
                let provider = settings.providers.iter().find(|p| p.id == j.provider).map_or("removed provider".to_string(), provider_name);
                let progress = if j.size > 0 { j.sent as f32 / j.size as f32 } else { 0.0 };
                let state = match j.state {
                    State::Queued => "Queued".to_string(),
                    State::Uploading => format!("Uploading {:.0}% of {}", progress * 100.0, size(j.size)),
                    State::Done => format!("Uploaded · {}", size(j.size)),
                    State::Failed => format!("Failed: {}", j.error),
                    State::Canceled => "Canceled".to_string(),
                };
                UploadRow {
                    id: j.id as i32,
                    title: j.path.file_stem().unwrap_or_default().to_string_lossy().as_ref().into(),
                    detail: format!("{provider} · {state}").into(),
                    progress,
                    state: j.state as i32,
                }
            })
            .collect();
        self.window.set_uploads(ModelRc::new(VecModel::from(rows)));
        self.window.set_uploads_hint(if waiting { "Waiting for an unmetered connection. Turn on \"Upload when on metered connection\" to upload now.".into() } else { "".into() });
    }

    pub fn copy_link(&self, link: Result<String, String>) {
        match link {
            Ok(url) => match hwnd(&self.window).map(|h| copy_text(h, &url)) {
                Some(Ok(())) => self.toast("Link copied"),
                _ => self.toast("Could not copy the link"),
            },
            Err(e) => self.toast(&format!("No link: {e}")),
        }
    }

    fn set_columns(&self, n: usize) {
        self.library_grid.set_columns(n);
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
            .filter(|c| c.favorite || !w.get_favorites_only())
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
        // Clips that are no longer shown leave the selection.
        let kept: HashSet<PathBuf> = view.iter().filter(|c| self.library_grid.selected.borrow().contains(&c.path)).map(|c| c.path.clone()).collect();
        self.library_grid.set(view);
        self.set_selection(kept);
    }

    fn refresh_stats(&self) {
        let total: u64 = self.all.iter().map(|c| c.size).sum();
        let secs: f64 = self.all.iter().map(|c| c.duration).sum();
        let minutes = (secs / 60.0).round() as u64;
        let shots = self.all.iter().filter(|c| library::is_image(&c.path)).count();
        let clips = self.all.len() - shots;
        self.window.set_stats(Stats {
            clips: clips.to_string().into(),
            storage: size(total).into(),
            duration: if minutes >= 60 { format!("{} h {} min", minutes / 60, minutes % 60) } else { format!("{minutes} min") }.into(),
            quality: self.quality.clone().into(),
        });

        // Storage page.
        let shots = if shots > 0 { format!(" and {shots} screenshot{}", if shots == 1 { "" } else { "s" }) } else { String::new() };
        self.window.set_clips_size(format!("{} in {clips} clips{shots}", size(total)).into());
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
        if is_exe(&path) {
            // A game icon: it may appear on any clip card and in the games list.
            self.library_grid.refresh();
            for i in 0..self.games_model.row_count() {
                let mut row = self.games_model.row_data(i).unwrap();
                if row.icon.size().width == 0 {
                    row.icon = self.thumbs.game_icon(&row.name);
                    self.games_model.set_row_data(i, row);
                }
            }
            if let Some(i) = self.process_paths.iter().position(|p| *p == path)
                && let Some(mut row) = self.processes.row_data(i)
            {
                row.icon = self.thumbs.get(&path);
                self.processes.set_row_data(i, row);
            }
        } else {
            self.library_grid.changed(&path);
        }
    }

    /// Fills every settings control from `s`.
    pub fn load_settings(&mut self, s: &Settings) {
        self.mic_volume.store(s.microphone_volume, Ordering::Relaxed);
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
            resolution: Choice::with_custom(vec![None, Some(2160), Some(1440), Some(1080), Some(900), Some(720)], res_label),
            fps: Choice::with_custom(vec![30, 60, 120, 144], fps_labels),
            length: Choice::with_custom(vec![15, 30, 45, 60, 90, 120, 180, 300], length_label),
            bitrate: Choice::with_custom(vec![6, 10, 15, 20, 30, 40, 50, 80], |v| format!("{v} Mbps")),
            encoder: Choice::new(std::iter::once("auto".to_string()).chain(encoders).collect(), &s.encoder, |v| {
                if v == "auto" { "Automatic (recommended)".into() } else { v.clone() }
            }),
            codec: Choice::new(encoder::available_codecs(), &s.codec, |c| match c {
                Codec::H264 => "H.264 (plays everywhere)".into(),
                c => c.label().into(),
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
            share_keep: Choice::new(vec![1, 3, 7, 30], &s.share_keep_days, |d| if *d == 1 { "1 day".into() } else { format!("{d} days") }),
        };
        let c = &self.choices;
        let w = &self.window;
        w.set_resolution_options(c.resolution.model());
        w.set_fps_options(c.fps.model());
        w.set_length_options(c.length.model());
        w.set_bitrate_options(c.bitrate.model());
        w.set_encoder_options(c.encoder.model());
        w.set_codec_options(c.codec.model());
        w.set_capture_options(c.capture.model());
        w.set_output_devices(c.system_device.model());
        w.set_input_devices(c.microphone_device.model());
        w.set_share_keep_options(c.share_keep.model());
        let presets: Vec<SharedString> = share::PRESETS.iter().map(|(n, b)| format!("{n} ({:.1} MB)", *b as f64 / share::MB).into()).chain(["Custom".into()]).collect();
        w.set_share_presets(ModelRc::new(VecModel::from(presets)));
        w.set_settings(UiSettings {
            resolution: c.resolution.index(&s.height),
            fps: c.fps.index(&s.fps),
            length: c.length.index(&s.replay_seconds),
            bitrate: c.bitrate.index(&s.bitrate_mbps),
            // What a "Custom" entry starts from: the current value.
            resolution_custom: s.height.map_or(String::new(), |h| h.to_string()).into(),
            fps_custom: s.fps.to_string().into(),
            length_custom: s.replay_seconds.to_string().into(),
            bitrate_custom: s.bitrate_mbps.to_string().into(),
            encoder: c.encoder.index(&s.encoder),
            codec: c.codec.index(&s.codec),
            capture: c.capture.index(&s.capture),
            desktop_mode: s.desktop_mode,
            system_audio: s.system_audio,
            game_audio_only: s.game_audio_only,
            system_device: c.system_device.index(&s.system_audio_device),
            microphone: s.microphone,
            microphone_device: c.microphone_device.index(&s.microphone_device),
            system_volume: s.system_volume as i32,
            microphone_volume: s.microphone_volume as i32,
            hotkey: s.hotkey.clone().into(),
            screenshot_hotkey: s.screenshot_hotkey.clone().into(),

            startup: s.launch_on_startup,
            notifications: s.notifications,
            clips_dir: s.clips_dir.display().to_string().into(),
            auto_upload: s.auto_upload,
            delete_after_upload: s.delete_after_upload,
            upload_metered: s.upload_on_metered,
            check_updates: s.check_updates,
            telemetry: s.telemetry,
            developer_mode: s.developer_mode,
            light: s.light_mode,
            accent: s.accent as i32,
            animations: s.animations,
            share_preset: s.share_preset.min(share::CUSTOM as u32) as i32,
            share_mode: share::Mode::ALL.iter().position(|m| *m == s.share_mode).unwrap_or(1) as i32,
            share_auto: s.share_auto,
            share_defer: s.share_defer,
            share_keep: c.share_keep.index(&s.share_keep_days),
            save_sound: s.save_sound,
            cleanup_gb: CLEANUP_GB.iter().position(|v| *v == s.cleanup_gb).unwrap_or(0) as i32,
            cleanup_days: CLEANUP_DAYS.iter().position(|v| *v == s.cleanup_days).unwrap_or(0) as i32,
        });
        let theme = w.global::<Theme>();
        theme.set_light(s.light_mode);
        theme.set_accent_index(s.accent.min(7) as i32);
        // Only on a change: Slint re-sends the window icon whenever the image differs.
        if self.icon_accent != Some(s.accent) {
            self.icon_accent = Some(s.accent);
            w.set_app_icon(tinted(&w.get_white_icon(), theme.get_accent()));
        }
        theme.set_animations(s.animations);
        w.global::<Palette>().set_color_scheme(if s.light_mode { slint::language::ColorScheme::Light } else { slint::language::ColorScheme::Dark });
        self.light = s.light_mode;
        self.title_bar();
        let mb = s.codec.bitrate(s.bitrate_mbps) as f64 * (s.replay_seconds + 1) as f64 / 8.0;
        let held = if s.desktop_mode { "Kept in memory all the time in desktop mode" } else { "Kept in memory while a game runs" };
        w.set_buffer_hint(format!("{held}: about {mb:.0} MB (at most 4 GB: longer custom lengths are shortened).").into());
        self.quality = format!("{} / {} FPS", s.height.map_or("Native".into(), |h| format!("{h}p")), s.fps);

        // Games page: custom games first, then the built-in list, then games detected and recorded
        // before (still installed), so those can be switched off too.
        let mut rows = Vec::new();
        self.game_rows.clear();
        let detected = s.game_paths.iter().filter(|(_, p)| p.exists()).filter_map(|(name, p)| {
            Some((Game { name: name.clone(), exe: p.file_name()?.to_string_lossy().into_owned(), title_contains: None }, false))
        });
        for (g, custom) in s.custom_games.iter().map(|g| (g.clone(), true)).chain(games::builtin().into_iter().map(|g| (g, false))).chain(detected) {
            if self.game_rows.iter().any(|(exe, _)| exe.eq_ignore_ascii_case(&g.exe)) {
                continue; // a custom entry overrides the built-in one
            }
            let enabled = !s.excluded_games.iter().any(|e| e.eq_ignore_ascii_case(&g.exe));
            let exe = match &g.title_contains {
                Some(t) => format!("{} (window title contains \"{t}\")", g.exe),
                None => g.exe.clone(),
            };
            rows.push(GameRow { icon: self.thumbs.game_icon(&g.name), initial: initial(&g.name).into(), name: g.name.clone().into(), exe: exe.into(), custom, enabled });
            self.game_rows.push((g.exe, custom));
        }
        self.games_model.set_vec(rows);

        self.set_game_paths(&s.game_paths);
        if self.zoom != s.zoom {
            self.set_zoom(s.zoom);
        }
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
            // "Custom" has no preset value: the typed number (an unreadable one keeps the setting).
            height: c.resolution.value(u.resolution).or_else(|| custom(&u.resolution_custom).map(Some)).unwrap_or(base.height),
            fps: c.fps.value(u.fps).or_else(|| custom(&u.fps_custom)).unwrap_or(base.fps),
            replay_seconds: c.length.value(u.length).or_else(|| custom(&u.length_custom)).unwrap_or(base.replay_seconds),
            bitrate_mbps: c.bitrate.value(u.bitrate).or_else(|| custom(&u.bitrate_custom)).unwrap_or(base.bitrate_mbps),
            encoder: c.encoder.value(u.encoder).unwrap_or_else(|| base.encoder.clone()),
            codec: c.codec.value(u.codec).unwrap_or(base.codec),
            capture: c.capture.value(u.capture).unwrap_or(base.capture),
            desktop_mode: u.desktop_mode,
            system_audio: u.system_audio,
            game_audio_only: u.game_audio_only,
            system_audio_device: c.system_device.value(u.system_device).unwrap_or_else(|| base.system_audio_device.clone()),
            microphone: u.microphone,
            microphone_device: c.microphone_device.value(u.microphone_device).unwrap_or_else(|| base.microphone_device.clone()),
            system_volume: u.system_volume.max(0) as u32,
            microphone_volume: u.microphone_volume.max(0) as u32,
            hotkey: u.hotkey.to_string(),
            screenshot_hotkey: u.screenshot_hotkey.to_string(),
            launch_on_startup: u.startup,
            notifications: u.notifications,
            auto_upload: u.auto_upload,
            delete_after_upload: u.delete_after_upload,
            upload_on_metered: u.upload_metered,
            check_updates: u.check_updates,
            telemetry: u.telemetry,
            developer_mode: u.developer_mode,
            light_mode: u.light,
            accent: u.accent.max(0) as u32,
            animations: u.animations,
            share_preset: u.share_preset.clamp(0, share::CUSTOM as i32) as u32,
            share_mode: share::Mode::ALL[u.share_mode.clamp(0, 2) as usize],
            share_auto: u.share_auto,
            share_defer: u.share_defer,
            share_keep_days: c.share_keep.value(u.share_keep).unwrap_or(base.share_keep_days),
            save_sound: u.save_sound,
            cleanup_gb: CLEANUP_GB.get(u.cleanup_gb as usize).copied().unwrap_or(base.cleanup_gb),
            cleanup_days: CLEANUP_DAYS.get(u.cleanup_days as usize).copied().unwrap_or(base.cleanup_days),
            ..base.clone()
        }
    }
}

/// A number typed in a "Custom" box, e.g. " 75 ".
fn custom(text: &str) -> Option<u32> {
    text.trim().parse().ok()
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
    /// Presets plus a last "Custom…" entry, whose value is typed in a box beside the dropdown.
    fn with_custom(values: Vec<T>, label: impl Fn(&T) -> String) -> Self {
        let labels = values.iter().map(|v| label(v).into()).chain(["Custom…".into()]).collect();
        Self { values, labels }
    }
    /// A value that is not a preset selects "Custom…" when there is one.
    fn index(&self, v: &T) -> i32 {
        let custom = if self.labels.len() > self.values.len() { self.values.len() } else { 0 };
        self.values.iter().position(|x| x == v).unwrap_or(custom) as i32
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
    codec: Choice<Codec>,
    capture: Choice<CaptureMode>,
    system_device: Choice<Option<String>>,
    microphone_device: Choice<Option<String>>,
    share_keep: Choice<u32>,
}

/// Clips laid out in rows of `columns` cards. Only the rows on screen are built
/// (the list view is virtualized), and their thumbnails are loaded on demand.
struct Grid {
    clips: RefCell<Vec<ClipInfo>>,
    columns: Cell<usize>,
    thumbs: Rc<ThumbCache>,
    notify: ModelNotify,
    /// Clips picked for a group action (Ctrl/Shift-click, the check mark, arrow keys).
    selected: RefCell<HashSet<PathBuf>>,
    /// The clip just saved, highlighted for a few seconds.
    fresh: RefCell<Option<PathBuf>>,
}

impl Grid {
    fn new(thumbs: Rc<ThumbCache>) -> Self {
        Self { clips: RefCell::new(Vec::new()), columns: Cell::new(4), thumbs, notify: ModelNotify::default(), selected: RefCell::default(), fresh: RefCell::default() }
    }
    fn refresh(&self) {
        self.notify.reset();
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
        self.clips.borrow().len().div_ceil(self.columns.get())
    }
    fn row_data(&self, row: usize) -> Option<ClipRow> {
        let clips = self.clips.borrow();
        let cols = self.columns.get();
        let cards: Vec<ClipData> = clips.get(row * cols..((row + 1) * cols).min(clips.len()))?.iter().map(|c| card(c, &self.thumbs, self.selected.borrow().contains(&c.path), self.fresh.borrow().as_ref() == Some(&c.path))).collect();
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
    /// Game name → its executable, whose icon is the game's icon.
    game_paths: RefCell<BTreeMap<String, PathBuf>>,
}

impl ThumbCache {
    fn new(tx: mpsc::Sender<PathBuf>) -> Self {
        Self { images: RefCell::default(), tick: Cell::new(0), requested: RefCell::default(), tx, game_paths: RefCell::default() }
    }
    /// The game's icon (loaded on demand), or an empty image if none is known yet.
    fn game_icon(&self, game: &str) -> Image {
        // Clips know their game by its folder, which can't have every character ("Halo: Reach").
        let paths = self.game_paths.borrow();
        let path = paths.get(game).or_else(|| paths.iter().find(|(name, _)| crate::app::sanitize(name) == game).map(|(_, p)| p)).cloned();
        drop(paths);
        path.map_or_else(Image::default, |p| self.get(&p))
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
                let pixels = if is_exe(&path) { shell_image(&path, (ICON_SIZE, ICON_SIZE), SIIGBF_ICONONLY, false) } else { shell_image(&path, THUMB_SIZE, SIIGBF_THUMBNAILONLY, true) };
                let _ = slint::invoke_from_event_loop(move || with_ui(move |ui| ui.on_thumbnail(path, pixels)));
            }
        })
        .expect("spawn thumbnail thread");
    tx
}

fn is_exe(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"))
}

/// A file's thumbnail or icon from the Windows shell, as RGBA. `opaque` drops alpha (video frames).
fn shell_image(path: &Path, size: (i32, i32), flags: SIIGBF, opaque: bool) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    unsafe {
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None).ok()?;
        let size = windows::Win32::Foundation::SIZE { cx: size.0, cy: size.1 };
        let bitmap: HBITMAP = factory.GetImage(size, flags).ok()?;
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
                // BGRA → RGBA; video frames are opaque, icons keep their alpha.
                for px in buf.make_mut_slice() {
                    std::mem::swap(&mut px.r, &mut px.b);
                    if opaque {
                        px.a = 255;
                    }
                }
                result = Some(buf);
            }
        }
        let _ = DeleteObject(bitmap.into());
        result
    }
}

/// `white` (a white shape on transparency) in the color `c`.
fn tinted(white: &Image, c: slint::Color) -> Image {
    let Some(mut px) = white.to_rgba8() else { return white.clone() };
    for p in px.make_mut_slice() {
        (p.r, p.g, p.b) = (crate::app::tint(p.r, c.red()), crate::app::tint(p.g, c.green()), crate::app::tint(p.b, c.blue()));
    }
    Image::from_rgba8(px)
}

fn card(c: &ClipInfo, thumbs: &ThumbCache, selected: bool, fresh: bool) -> ClipData {
    ClipData {
        path: c.path.to_string_lossy().as_ref().into(),
        title: title(c).into(),
        // shortcut: Slint ints are 32-bit, so this holds until 2038; pass an offset then.
        created: c.created as i32,
        date: local_date(c.created).into(),
        size: size(c.size).into(),
        duration: clock(c.duration.round() as u64).into(),
        image: library::is_image(&c.path),
        thumb: thumbs.get(&c.path),
        icon: thumbs.game_icon(&c.game),
        initial: initial(game_label(&c.game)).into(),
        favorite: c.favorite,
        selected,
        fresh,
    }
}

/// Window subclass: after a move to a monitor with another scale (winit then sets that scale),
/// the zoom is applied again.
unsafe extern "system" fn dpi_subclass(h: windows::Win32::Foundation::HWND, msg: u32, wp: windows::Win32::Foundation::WPARAM, lp: windows::Win32::Foundation::LPARAM, _: usize, _: usize) -> windows::Win32::Foundation::LRESULT {
    let r = unsafe { windows::Win32::UI::Shell::DefSubclassProc(h, msg, wp, lp) };
    if msg == windows::Win32::UI::WindowsAndMessaging::WM_DPICHANGED {
        Timer::single_shot(Duration::from_millis(50), || with_ui(|ui| ui.apply_zoom()));
    }
    r
}

/// An S3 client from the provider form (the stored secret when the field is left empty).
fn form_s3(f: &ProviderForm) -> Result<S3, String> {
    let secret = if f.secret.is_empty() { secret::get(&f.id).unwrap_or_default() } else { f.secret.to_string() };
    let endpoint = f.endpoint.trim().trim_end_matches('/').to_string();
    if endpoint.is_empty() || f.bucket.trim().is_empty() || f.access_key.trim().is_empty() || secret.is_empty() {
        return Err("Enter the endpoint, bucket, access key ID and secret access key.".into());
    }
    cloud::http::split_url(&endpoint).map_err(|e| e.to_string())?;
    Ok(S3 { endpoint, region: f.region.trim().into(), bucket: f.bucket.trim().into(), access_key: f.access_key.trim().into(), secret, public_url: f.public_url.trim().into() })
}

/// The OAuth client for the Drive form: entered, previously saved, or built in.
fn form_client(f: &ProviderForm) -> Option<(String, String)> {
    if f.builtin_client {
        return gdrive::BUILT_IN_CLIENT.map(|(a, b)| (a.into(), b.into()));
    }
    let secret = if f.client_secret.is_empty() { secret::get(&format!("{}/client", f.id)).unwrap_or_default() } else { f.client_secret.to_string() };
    (!f.client_id.trim().is_empty() && !secret.is_empty()).then(|| (f.client_id.trim().to_string(), secret))
}

impl crate::app::App {
    /// Saves the provider dialog into settings (secrets into Credential Manager).
    pub(crate) fn save_provider_form(&mut self) {
        let Some(ui) = &self.ui else { return };
        let f = ui.window.get_provider_form();
        let mut p = self.settings.providers.iter().find(|p| p.id == f.id.as_str()).cloned().unwrap_or(Provider { id: f.id.to_string(), enabled: true, ..Default::default() });
        p.folder = f.folder.trim().to_string();
        if f.drive {
            let Some((client_id, client_secret)) = form_client(&f) else {
                return ui.set_form_status("Enter the OAuth client ID and secret.", true, false);
            };
            if f.account.is_empty() || secret::get(&p.id).is_none() {
                return ui.set_form_status("Sign in with Google first.", true, false);
            }
            p.kind = ProviderKind::Drive;
            p.account = f.account.to_string();
            p.share_links = f.share_links;
            p.client_id = if f.builtin_client { String::new() } else { client_id };
            if !f.builtin_client
                && let Err(e) = secret::set(&format!("{}/client", p.id), &client_secret)
            {
                return ui.set_form_status(&e.to_string(), true, false);
            }
        } else {
            let s3 = match form_s3(&f) {
                Ok(s3) => s3,
                Err(e) => return ui.set_form_status(&e, true, false),
            };
            if let Err(e) = secret::set(&p.id, &s3.secret) {
                return ui.set_form_status(&e.to_string(), true, false);
            }
            p.kind = ProviderKind::S3;
            (p.endpoint, p.region, p.bucket, p.access_key_id, p.public_url) = (s3.endpoint, s3.region, s3.bucket, s3.access_key, s3.public_url);
        }
        ui.window.set_provider_dialog(false);
        self.update_settings(|s| match s.providers.iter_mut().find(|x| x.id == p.id) {
            Some(x) => *x = p,
            None => s.providers.push(p),
        });
        self.uploads.send(uploads::Command::Refresh);
    }

    /// Upload from a clip menu or the player, with feedback in the window.
    pub(crate) fn upload_from_ui(&self, path: &Path) {
        let Some(ui) = &self.ui else { return };
        if self.upload(path) {
            let n = self.settings.providers.iter().filter(|p| p.enabled).count();
            ui.toast(&format!("Uploading to {n} provider{}", if n == 1 { "" } else { "s" }));
        } else {
            ui.toast("Add a storage provider on the Storage page first");
        }
    }
}

/// The clip in the Compress & Share dialog.
pub(crate) struct ShareCtx {
    path: PathBuf,
    start: f64,
    end: f64,
    tracks: Vec<bool>,
    probe: share::Probe,
    /// The job running for the dialog.
    job: Option<u64>,
}

/// What to do with a manual job's result.
pub(crate) struct ShareAction {
    copy: bool,
    save_to: Option<PathBuf>,
}

/// Sizes as chat apps count them (1 MB = 1,000,000 bytes), matching the presets.
fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / share::MB)
}

impl crate::app::App {
    /// Opens the Compress & Share dialog for `path`, or for the part `start..end` of it with the
    /// audio `tracks` chosen in the editor (`end` <= 0: the whole clip).
    pub(crate) fn open_share(&mut self, path: PathBuf, start: f64, end: f64, tracks: Vec<bool>) {
        let Some(ui) = &mut self.ui else { return };
        let probe = match share::probe(&path) {
            Ok(p) => p,
            Err(e) => return ui.toast(&format!("Can't share this clip: {e}")),
        };
        let s = &self.settings;
        let w = &ui.window;
        w.set_share_preset(s.share_preset.min(share::CUSTOM as u32) as i32);
        w.set_share_custom_mb(format!("{}", s.share_custom_mb).into());
        w.set_share_mode(share::Mode::ALL.iter().position(|m| *m == s.share_mode).unwrap_or(1) as i32);
        let length = if end > 0.0 { end.min(probe.duration) - start } else { probe.duration };
        let part = if length < probe.duration - 0.05 { format!(" of {}", clock(probe.duration.round() as u64)) } else { String::new() };
        let title = ui.all.iter().find(|c| c.path == path).map_or_else(|| path.file_stem().unwrap_or_default().to_string_lossy().into_owned(), title);
        w.set_share(ShareInfo {
            thumb: ui.thumbs.get(&path),
            title: title.into(),
            info: format!("{}{part} · {} × {} · {}", clock(length.round() as u64), probe.width, probe.height, mb(probe.size)).into(),
            ..Default::default()
        });
        ui.share = Some(ShareCtx { path, start, end, tracks, probe, job: None });
        self.share_estimate();
        if let Some(ui) = &self.ui {
            ui.window.set_share_open(true);
        }
    }

    /// The request the dialog describes, or why there is none.
    fn share_request(&self) -> Option<Result<share::Request, String>> {
        let ui = self.ui.as_ref()?;
        let ctx = ui.share.as_ref()?;
        let w = &ui.window;
        let preset = w.get_share_preset().max(0) as usize;
        let custom: f64 = w.get_share_custom_mb().trim().replace(',', ".").parse().unwrap_or(0.0);
        if preset == share::CUSTOM && !(1.0..=4000.0).contains(&custom) {
            return Some(Err("Enter a size between 1 and 4000 MB.".into()));
        }
        Some(Ok(share::Request {
            src: ctx.path.clone(),
            start: ctx.start,
            end: ctx.end,
            tracks: ctx.tracks.clone(),
            target: share::preset_bytes(preset, custom),
            mode: share::Mode::ALL[(w.get_share_mode().clamp(0, 2)) as usize],
        }))
    }

    /// Updates the dialog's size estimate after a change; a finished result is cleared.
    pub(crate) fn share_estimate(&mut self) {
        let gaming = self.gaming();
        let Some(request) = self.share_request() else { return };
        let Some(ui) = &self.ui else { return };
        let Some(ctx) = &ui.share else { return };
        let mut info = ui.window.get_share();
        if info.state == 1 || info.state == 2 {
            return;
        }
        info.estimate = match request.and_then(|r| share::strategy(&ctx.probe, &r).map(|s| (s.estimate(&ctx.probe, &r), s))) {
            Ok((bytes, share::Strategy::Original)) => format!("Already fits: shared as it is ({})", mb(bytes)),
            Ok((bytes, share::Strategy::Remux)) => format!("≈ {} · no re-encoding needed", mb(bytes)),
            Ok((bytes, share::Strategy::Encode(p))) => format!("≈ {} · {} × {} · {} fps", mb(bytes), p.width, p.height, p.fps),
            Err(e) => e,
        }
        .into();
        info.state = 0;
        info.status = "".into();
        info.gaming = gaming;
        ui.window.set_share(info);
    }

    /// "Compress & Copy" (`copy`) or "Compress & Save" (asks where first).
    pub(crate) fn share_start(&mut self, copy: bool) {
        let Some(request) = self.share_request() else { return };
        let request = match request {
            Ok(r) => r,
            Err(e) => {
                if let Some(ui) = &self.ui {
                    let mut info = ui.window.get_share();
                    (info.state, info.status) = (4, e.into());
                    ui.window.set_share(info);
                }
                return;
            }
        };
        // Remembers a custom size for next time.
        if request.target != share::preset_bytes(0, 0.0) && self.ui.as_ref().is_some_and(|ui| ui.window.get_share_preset() as usize == share::CUSTOM) {
            let custom = request.target as f64 / share::MB;
            self.update_settings(|s| s.share_custom_mb = custom);
        }
        if copy {
            return self.share_run(request, ShareAction { copy: true, save_to: None });
        }
        let Some(ui) = &self.ui else { return };
        let owner = hwnd(&ui.window).map_or(0, |h| h.0 as isize);
        let stem = request.src.file_stem().unwrap_or_default().to_string_lossy();
        save_path(owner, &format!("{stem} (shared).mp4"), move |dest| {
            with_app(move |a| a.share_run(request, ShareAction { copy: false, save_to: Some(dest) }));
        });
    }

    fn share_run(&mut self, request: share::Request, action: ShareAction) {
        // Compressing from the dialog starts right away, also while gaming.
        let defer = false;
        self.next_share += 1;
        let id = self.next_share;
        self.share_actions.insert(id, action);
        self.sharer.start(share::Job { id, request, defer, auto: false });
        if let Some(ui) = &mut self.ui
            && let Some(ctx) = &mut ui.share
        {
            ctx.job = Some(id);
            let mut info = ui.window.get_share();
            (info.state, info.progress, info.status) = (2, 0.0, "Starting…".into());
            ui.window.set_share(info);
        }
    }

    pub(crate) fn share_cancel(&mut self) {
        if let Some(id) = self.ui.as_ref().and_then(|ui| ui.share.as_ref()?.job) {
            self.sharer.cancel(id);
        }
    }

    /// Compresses a new clip in the background with the default settings, so sharing it later
    /// comes straight from the cache.
    pub(crate) fn prepare_share(&mut self, path: &Path) {
        let s = &self.settings;
        let request = share::Request::whole(path.to_path_buf(), share::preset_bytes(s.share_preset as usize, s.share_custom_mb), s.share_mode);
        self.next_share += 1;
        self.sharer.start(share::Job { id: self.next_share, request, defer: s.share_defer, auto: true });
    }

    pub(crate) fn on_share(&mut self, event: share::Event) {
        // The dialog, if it is open for job `id`.
        fn dialog(a: &crate::app::App, id: u64) -> Option<(&MainWindow, ShareInfo)> {
            a.ui.as_ref().filter(|ui| ui.share.as_ref().and_then(|c| c.job) == Some(id)).map(|ui| (&ui.window, ui.window.get_share()))
        }
        match event {
            share::Event::Waiting { id } => {
                if let Some((w, mut info)) = dialog(self, id) {
                    (info.state, info.progress, info.status) = (1, 0.0, "Waits until you stop playing. You can close this; the file is copied when it's ready.".into());
                    w.set_share(info);
                }
            }
            share::Event::Progress { id, fraction, pass } => {
                if let Some((w, mut info)) = dialog(self, id) {
                    let pct = (fraction * 100.0).round();
                    info.status = if pass > 1 { format!("Too big, compressing again ({pass})… {pct}%") } else { format!("Compressing… {pct}%") }.into();
                    (info.state, info.progress) = (2, fraction);
                    w.set_share(info);
                }
            }
            share::Event::Done { id, auto, request, result } => {
                let action = self.share_actions.remove(&id);
                if result.is_ok() {
                    crate::telemetry::track("clip_compressed", serde_json::json!({ "auto": if auto { "yes" } else { "no" } }));
                }
                if auto {
                    if let Ok(out) = &result {
                        log::log(format!("prepared {} for sharing: {} bytes", request.src.display(), out.bytes));
                    }
                    return;
                }
                // Does what was asked; the outcome is the dialog's status line.
                let outcome = result.and_then(|out| {
                    let done = match &action {
                        Some(ShareAction { copy: true, .. }) => crate::share::copy_file(self.hwnd, &out.path).map(|_| "Copied. Paste it into Discord with Ctrl+V.".to_string()).map_err(|e| format!("Couldn't copy the file: {}", e.message())),
                        Some(ShareAction { save_to: Some(dest), .. }) => std::fs::copy(&out.path, dest).map(|_| format!("Saved as {}.", dest.file_name().unwrap_or_default().to_string_lossy())).map_err(|e| format!("Couldn't save the file: {e}")),
                        _ => Ok(String::new()),
                    }?;
                    Ok((out, done))
                });
                let open = dialog(self, id).is_some();
                match outcome {
                    Ok((out, done)) => {
                        let discord = share::PRESETS[..2].iter().find(|p| out.bytes <= p.1);
                        let badge = match discord {
                            Some(_) => "Discord Ready".to_string(),
                            None => format!("Fits {}", mb(request.target)),
                        };
                        if let Some((w, mut info)) = dialog(self, id) {
                            info.state = 3;
                            info.result_size = mb(out.bytes).into();
                            info.fits = out.bytes <= request.target;
                            info.badge = badge.into();
                            info.status = format!("{done}\n{}{}", out.note, if out.cached { " · reused from earlier" } else { "" }).into();
                            w.set_share(info);
                        } else if action.as_ref().is_some_and(|a| a.copy) {
                            self.notify("Ready to paste", &format!("{} ({}) is on the clipboard. Paste it into Discord with Ctrl+V.", request.src.file_stem().unwrap_or_default().to_string_lossy(), mb(out.bytes)), false);
                        }
                    }
                    Err(e) if e == "cancelled" => {
                        if let Some((w, mut info)) = dialog(self, id) {
                            (info.state, info.status) = (0, "".into());
                            w.set_share(info);
                        }
                    }
                    Err(e) => {
                        if let Some((w, mut info)) = dialog(self, id) {
                            (info.state, info.status) = (4, format!("Compression failed: {e}").into());
                            w.set_share(info);
                        } else if !open {
                            self.notify("Couldn't compress the clip", &e, true);
                        }
                    }
                }
            }
        }
    }
}

/// A "Save as" dialog on its own thread; `done` runs on the UI thread with the chosen path.
fn save_path(owner: isize, name: &str, done: impl FnOnce(PathBuf) + Send + 'static) {
    let name = HSTRING::from(name);
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = (|| -> windows::core::Result<PathBuf> {
            let dialog: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
            dialog.SetFileTypes(&[COMDLG_FILTERSPEC { pszName: w!("MP4 video"), pszSpec: w!("*.mp4") }])?;
            dialog.SetDefaultExtension(w!("mp4"))?;
            dialog.SetFileName(&name)?;
            dialog.SetTitle(w!("Save the compressed clip"))?;
            dialog.Show(Some(HWND(owner as _)))?;
            let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let text = path.to_string();
            CoTaskMemFree(Some(path.0 as _));
            Ok(PathBuf::from(text?))
        })();
        if let Ok(path) = result {
            let _ = slint::invoke_from_event_loop(move || done(path));
        }
    });
}

/// Puts text on the clipboard.
fn copy_text(owner: HWND, text: &str) -> windows::core::Result<()> {
    use windows::Win32::{
        Foundation::HANDLE,
        System::{
            DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
            Ole::CF_UNICODETEXT,
        },
    };
    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
    unsafe {
        OpenClipboard(Some(owner))?;
        let result = (|| {
            EmptyClipboard()?;
            let mem = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2)?;
            let ptr = GlobalLock(mem) as *mut u16;
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            let _ = GlobalUnlock(mem);
            SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(mem.0))).map(|_| ())
        })();
        let _ = CloseClipboard();
        result
    }
}

/// ClipZero records system audio first, then the microphone.
fn track_name(i: usize, count: usize) -> &'static str {
    match (count, i) {
        (1, _) => "Audio",
        (2, 0) => "Game audio",
        (2, 1) => "Microphone",
        _ => "Audio track",
    }
}

/// First letter of a name, for an icon placeholder.
fn initial(name: &str) -> String {
    name.chars().find(|c| c.is_alphanumeric()).map_or_else(|| "?".into(), |c| c.to_uppercase().collect())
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

/// The drag loop took the mouse release, so Slint never saw it: without this the card stays
/// pressed and hovered.
fn release_pointer(window: &MainWindow, owner: HWND) {
    use slint::platform::{PointerEventButton, WindowEvent};
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
        let _ = ScreenToClient(owner, &mut pt);
    }
    let win = window.window();
    let position = slint::LogicalPosition::new(pt.x as f32 / win.scale_factor(), pt.y as f32 / win.scale_factor());
    win.dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
    win.dispatch_event(WindowEvent::PointerMoved { position });
}

/// Starts a shell file drag (the drag image and cursor are Explorer's); returns when dropped.
fn drag_files(owner: HWND, paths: &[PathBuf]) -> windows::core::Result<()> {
    unsafe {
        // DoDragDrop needs OLE on this thread; a no-op if winit already did it.
        let _ = OleInitialize(None);
        let pidls: Vec<*mut ITEMIDLIST> = paths.iter().map(|p| ILCreateFromPathW(&HSTRING::from(p.as_os_str()))).filter(|p| !p.is_null()).collect();
        let result = (|| {
            let list: Vec<*const ITEMIDLIST> = pidls.iter().map(|p| *p as *const _).collect();
            let items = SHCreateShellItemArrayFromIDLists(&list)?;
            let data: IDataObject = items.BindToHandler(None, &BHID_DataObject)?;
            SHDoDragDrop(Some(owner), &data, None, DROPEFFECT_COPY | DROPEFFECT_LINK)?;
            Ok(())
        })();
        for p in pidls {
            ILFree(Some(p));
        }
        result
    }
}

/// A typed time:"65", "65.5", "1:05", "1:05.5" or "1:02:03", in seconds.
fn parse_time(text: &str) -> Option<f64> {
    let mut secs = 0.0;
    for (i, part) in text.trim().split(':').enumerate() {
        let v: f64 = part.trim().parse().ok().filter(|v: &f64| v.is_finite() && *v >= 0.0)?;
        secs = if i == 0 { v } else { secs * 60.0 + v };
        if i > 2 {
            return None;
        }
    }
    Some(secs)
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Local time of day, e.g. "11:24 PM".
fn local_time(unix: i64) -> String {
    let Some(t) = local_systemtime(unix) else { return String::new() };
    let h = t.wHour % 12;
    format!("{}:{:02} {}", if h == 0 { 12 } else { h }, t.wMinute, if t.wHour < 12 { "AM" } else { "PM" })
}

fn local_systemtime(unix: i64) -> Option<SYSTEMTIME> {
    let ft = ((unix + 11_644_473_600) * 10_000_000) as u64;
    let ft = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err() {
            return None;
        }
    }
    Some(local)
}

fn local_date(unix: i64) -> String {
    let Some(local) = local_systemtime(unix) else { return String::new() };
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
fn pick_path(owner: isize, folder: bool, title: &str, done: impl FnOnce(PathBuf) + Send + 'static) {
    let title = HSTRING::from(title);
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = (|| -> windows::core::Result<PathBuf> {
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            if folder {
                dialog.SetOptions(dialog.GetOptions()? | FOS_PICKFOLDERS)?;
            } else {
                dialog.SetFileTypes(&[COMDLG_FILTERSPEC { pszName: w!("Programs"), pszSpec: w!("*.exe") }])?;
            }
            dialog.SetTitle(&title)?;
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
        ClipInfo { path: path.into(), game: game.into(), created: 0, size: 0, duration: 0.0, width: 0, height: 0, favorite: false }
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
    fn custom_choices() {
        let c = Choice::with_custom(vec![30u32, 60], |v| format!("{v} FPS"));
        assert_eq!(c.labels.len(), 3);
        assert_eq!((c.index(&60), c.index(&75)), (1, 2), "a value that is no preset selects Custom");
        assert_eq!((c.value(1), c.value(2)), (Some(60), None), "Custom's value is the typed one");
        assert_eq!((custom(" 75 "), custom("fast")), (Some(75), None));
        // Choices without Custom still list the current value instead.
        assert_eq!(Choice::new(vec![1u32, 3], &5, |v| v.to_string()).index(&5), 2);
    }

    #[test]
    fn typed_times() {
        assert_eq!(parse_time("65"), Some(65.0));
        assert_eq!(parse_time(" 1:05.5 "), Some(65.5));
        assert_eq!(parse_time("1:02:03"), Some(3723.0));
        assert_eq!(parse_time("0:12.5"), Some(12.5));
        for bad in ["", "abc", "1:", "-3", "1:2:3:4", "inf"] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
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
