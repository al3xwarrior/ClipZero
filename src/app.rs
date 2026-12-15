//! The application: tray icon, global hotkey, game detection, notifications,
//! autostart and the main window, all driven by one message loop (Slint's,
//! which also dispatches the hidden tray window's messages).
//!
//! Wake-ups come from:
//! - a foreground-window event hook (game detection),
//! - a thread-pool wait on the game's process handle (game exit),
//! - `WM_HOTKEY`, tray-icon messages, and messages posted by recording and save threads,
//! - in desktop mode only, a 250 ms timer that checks which monitor the focused window and the
//!   cursor are on (two cheap calls; no event says a window moved to another monitor).

use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::c_void,
    path::{Path, PathBuf},
    sync::{
        Arc,
        OnceLock,
        atomic::{AtomicBool, AtomicIsize, Ordering},
    },
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::{BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits, MONITOR_DEFAULTTONEAREST, MonitorFromPoint, MonitorFromWindow, ReleaseDC, SetDIBits},
        Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFShutdown, MFStartup},
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
            LibraryLoader::GetModuleHandleW,
            Threading::*,
        },
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey},
            Shell::*,
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

use slint::ComponentHandle;

use crate::{
    autostart,
    capture::Target,
    cloud::uploads::{self, Uploads},
    games::{Detector, Game},
    hotkey,
    log::{log, timestamp},
    mux,
    session::{EventSink, Session, SessionConfig, SessionEvent},
    settings::{CaptureMode, Settings, app_dir},
};

const WM_TRAY: u32 = WM_APP + 1;
const WM_SESSION_EVENT: u32 = WM_APP + 2;
const WM_CLIP_DONE: u32 = WM_APP + 3;
const WM_GAME_EXIT: u32 = WM_APP + 4;
const WM_FOREGROUND: u32 = WM_APP + 5;
const WM_SECOND_INSTANCE: u32 = WM_APP + 6;
const WM_SHOT_DONE: u32 = WM_APP + 7;
const CLASS: PCWSTR = w!("ClipZero.Background");
const HOTKEY_ID: i32 = 1;
const SHOT_HOTKEY_ID: i32 = 2;
const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");
const ICON_WHITE_PNG: &[u8] = include_bytes!("../assets/icon-white.png");
/// The accent colors (Settings › Appearance), as 0xRRGGBB: the window's Theme.accents and the tray icon.
pub(crate) const ACCENTS: [u32; 8] = [0xfbb80b, 0xff7a1a, 0xef4444, 0xec4899, 0x8b5cf6, 0x3b82f6, 0x14b8a6, 0x22c55e];

const ID_SAVE: usize = 10;
const ID_PAUSE: usize = 11;
const ID_OPEN_FOLDER: usize = 12;
const ID_SETTINGS: usize = 13;
const ID_STARTUP: usize = 15;
const ID_EXIT: usize = 16;
const ID_OPEN: usize = 17;
const ID_DESKTOP: usize = 18;
/// What desktop-mode recordings are called: their folder and name in the library.
const DESKTOP: &str = "Desktop";
/// Settings page index in the window (see ui/main.slint).
const PAGE_SETTINGS: i32 = 3;
/// Tray icon selected with the keyboard (NIN_SELECT | NINF_KEY; not exported by the windows crate).
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;

static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs `f` with the app, now or, if the app is busy (e.g. inside a nested
/// message loop) or still starting up, right after the current event.
pub(crate) fn with_app(f: impl FnOnce(&mut App) + 'static) {
    let f = RefCell::new(Some(f));
    let run = move || {
        APP.with(|a| match a.try_borrow_mut().as_deref_mut() {
            Ok(Some(app)) => {
                if let Some(f) = f.borrow_mut().take() {
                    f(app);
                }
                true
            }
            _ => false,
        })
    };
    if !run() {
        slint::Timer::single_shot(Duration::ZERO, move || {
            run();
        });
    }
}

/// Like [`with_app`], for the main window; does nothing if it is closed.
pub(crate) fn with_ui(f: impl FnOnce(&mut crate::ui::Ui) + 'static) {
    with_app(|a| {
        if let Some(ui) = a.ui.as_mut() {
            f(ui);
        }
    });
}

fn main_hwnd() -> HWND {
    HWND(MAIN_HWND.load(Ordering::Relaxed) as _)
}

/// The clip-saved sound: two short rising notes, made here so it plays even with Windows sounds off.
/// Writes BGRA rows as an RGB PNG (captured frames have no meaningful alpha).
fn write_png(path: &std::path::Path, w: u32, h: u32, bgra: &[u8]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let rgb: Vec<u8> = bgra.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]).collect();
    let mut png = png::Encoder::new(std::io::BufWriter::new(std::fs::File::create(path)?), w, h);
    png.set_color(png::ColorType::Rgb);
    // Fast: a 4K frame compresses in a fraction of a second while a game runs.
    png.set_compression(png::Compression::Fast);
    png.write_header()?.write_image_data(&rgb)?;
    Ok(())
}

fn chime() {
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    static WAV: OnceLock<Vec<u8>> = OnceLock::new();
    let wav = WAV.get_or_init(chime_wav);
    unsafe {
        let _ = PlaySoundW(PCWSTR(wav.as_ptr() as _), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT);
    }
}

/// The chime as a WAV file (22 kHz, 16-bit mono).
fn chime_wav() -> Vec<u8> {
    {
        const RATE: u32 = 22_050;
        let mut pcm: Vec<i16> = Vec::new();
        for (freq, ms) in [(1046.5f32, 70u32), (1568.0, 120)] {
            let n = RATE * ms / 1000;
            for i in 0..n {
                let t = i as f32 / RATE as f32;
                // 4 ms fade-in, then an exponential fade-out: no clicks.
                let env = (t / 0.004).min(1.0) * (-t * 28.0).exp();
                pcm.push(((t * freq * std::f32::consts::TAU).sin() * env * 0.22 * i16::MAX as f32) as i16);
            }
        }
        let data = (pcm.len() * 2) as u32;
        let mut w = Vec::with_capacity(44 + data as usize);
        for (tag, v) in [(&b"RIFF"[..], 36 + data), (b"WAVE", u32::MAX), (b"fmt ", 16)] {
            w.extend_from_slice(tag);
            if v != u32::MAX {
                w.extend_from_slice(&v.to_le_bytes());
            }
        }
        w.extend_from_slice(&1u16.to_le_bytes()); // PCM
        w.extend_from_slice(&1u16.to_le_bytes()); // mono
        w.extend_from_slice(&RATE.to_le_bytes());
        w.extend_from_slice(&(RATE * 2).to_le_bytes());
        w.extend_from_slice(&2u16.to_le_bytes());
        w.extend_from_slice(&16u16.to_le_bytes());
        w.extend_from_slice(b"data");
        w.extend_from_slice(&data.to_le_bytes());
        w.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
        w
    }
}

#[cfg(test)]
mod chime_tests {
    use super::*;
    #[test]
    fn screenshots_are_rgb_pngs() {
        let path = std::env::temp_dir().join(format!("clipzero_png_test_{}.png", std::process::id()));
        // 3x2 BGRA: blue, green, red / white, black, grey; alpha is ignored.
        let bgra = [255, 0, 0, 0, 0, 255, 0, 9, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 128, 128, 128, 7];
        write_png(&path, 3, 2, &bgra).unwrap();
        let mut reader = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(&path).unwrap())).read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height, info.color_type), (3, 2, png::ColorType::Rgb));
        assert_eq!(&buf[..18], &[0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 0, 0, 0, 128, 128, 128]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn chime_is_a_valid_wav() {
        let w = super::chime_wav();
        let u32_at = |i: usize| u32::from_le_bytes(w[i..i + 4].try_into().unwrap());
        assert_eq!((&w[0..4], &w[8..16], &w[36..40]), (&b"RIFF"[..], &b"WAVEfmt "[..], &b"data"[..]));
        assert_eq!(u32_at(4) as usize, w.len() - 8);
        assert_eq!(u32_at(40) as usize, w.len() - 44);
        assert_eq!((u32_at(16), u32_at(24)), (16, 22_050));
    }
}

/// Posts a message carrying a boxed payload to the main window; the receiver
/// reclaims the box. If posting fails the payload is freed here.
fn post_boxed<T>(msg: u32, payload: T) {
    let p = Box::into_raw(Box::new(payload));
    if unsafe { PostMessageW(Some(main_hwnd()), msg, WPARAM(p as usize), LPARAM(0)) }.is_err() {
        drop(unsafe { Box::from_raw(p) });
    }
}

struct Recording {
    session: Session,
    game: Game,
    pid: u32,
    hwnd: isize,
    process: HANDLE,
    wait: HANDLE,
    id: u64,
    started: Instant,
    /// Desktop mode: the whole monitor `monitor`, recorded at `size`, with no game behind it.
    desktop: bool,
    monitor: isize,
    size: (u32, u32),
}

/// Desktop mode: which monitor to record. The focused window's monitor and the cursor's are
/// both watched, and whichever moved to another monitor last wins.
#[derive(Default)]
struct Follow {
    /// Monitor of the focused window, as last seen (0 = not looked yet).
    focus: isize,
    /// Monitor under the cursor, once it stayed there for two checks.
    cursor: isize,
    /// A monitor the cursor just moved onto, and for how many checks it has been there.
    cursor_new: (isize, u32),
    /// The monitor that changed last: the one to record.
    want: isize,
    /// A known game is in front, so automatic compression waits (`share_defer`).
    game_in_front: bool,
}

/// The monitor a focused window is on, or None for windows that say nothing about where the
/// user is: hidden or minimized ones, and the desktop itself, which spans every monitor.
fn focus_monitor(hwnd: HWND) -> Option<isize> {
    unsafe {
        if hwnd.is_invalid() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        let mut class = [0u16; 16];
        let n = GetClassNameW(hwnd, &mut class).max(0) as usize;
        if matches!(String::from_utf16_lossy(&class[..n]).as_str(), "Progman" | "WorkerW") {
            return None;
        }
        Some(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST).0 as isize)
    }
}

fn cursor_monitor() -> isize {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
        MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST).0 as isize
    }
}

/// The settings a running session was started with: a change restarts desktop recording.
/// The volumes are not among them: they change while it records.
fn session_settings(s: &Settings) -> impl PartialEq + use<> {
    (s.fps, s.bitrate_mbps, s.height, s.replay_seconds, s.encoder.clone(), s.codec, s.system_audio, s.microphone, s.system_audio_device.clone(), s.microphone_device.clone())
}

struct SavedClip {
    path: PathBuf,
    game: String,
    seconds: f64,
    bytes: u64,
}

pub(crate) struct App {
    pub(crate) hwnd: HWND,
    pub(crate) settings: Settings,
    detector: Detector,
    rec: Option<Recording>,
    paused: bool,
    /// When the save hotkey was last pressed, to ignore a double press.
    last_save_request: Option<Instant>,
    small_icon: HICON,
    large_icon: HICON,
    last_clip: Option<PathBuf>,
    next_id: u64,
    /// (pid, failures) to stop restarting a session that keeps failing.
    failures: (u32, u32),
    taskbar_created: u32,
    event_hook: HWINEVENTHOOK,
    /// Clip saves in progress; joined on exit so a save is never cut off.
    saves: Vec<std::thread::JoinHandle<()>>,
    pub(crate) ui: Option<crate::ui::Ui>,
    /// The last recording failure, shown in the window until the next recording starts.
    problem: Option<String>,
    pub(crate) uploads: Uploads,
    /// The upload queue as last reported, for the window.
    pub(crate) jobs: Vec<uploads::Job>,
    /// Compress & Share: the worker, and what to do with each manual job's result.
    pub(crate) sharer: crate::share::Sharer,
    pub(crate) share_actions: HashMap<u64, crate::ui::ShareAction>,
    pub(crate) next_share: u64,
    /// Space used per provider id, measured when the Storage page opens.
    pub(crate) usage: HashMap<String, Result<u64, String>>,
    pub(crate) upload_waiting: bool,
    /// A newer version, once a check found one.
    pub(crate) update: Option<crate::update::Update>,
    /// Update status for Settings › About ("", "Checking…", "Downloading… 40%", an error…).
    pub(crate) update_status: String,
    pub(crate) update_busy: bool,
    /// The last notification announced an update, so clicking it opens Settings.
    update_toast: std::cell::Cell<bool>,
    update_timer: slint::Timer,
    /// Hides the tray notification after a few seconds, even if it was hovered or clicked.
    notify_timer: slint::Timer,
    /// (window, tries): a foreground window that was not (yet) recordable is checked again.
    recheck: (isize, u32),
    recheck_timer: slint::Timer,
    /// The (clip, screenshot) hotkeys last registered, so a key in use is reported once.
    hotkeys_applied: [String; 2],
    /// Desktop mode: the monitor to record, and the timer that keeps it current.
    follow: Follow,
    desktop_timer: slint::Timer,
}

/// Runs the background app until the user exits it. Returns the process exit code.
pub fn run() -> i32 {
    // The uninstaller's "delete my data": the cloud secrets kept in Credential Manager.
    if std::env::args().any(|a| a == "--forget") {
        crate::cloud::secret::forget_all();
        return 0;
    }
    crate::log::init(&app_dir().join("clipzero.log"));
    std::panic::set_hook(Box::new(|info| log(format!("panic: {info}"))));
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // One instance only; a second launch just tells the first one to say hello.
        let _mutex = CreateMutexW(None, false, w!("Local\\ClipZero.SingleInstance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // Let the running instance bring its window to the front.
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            if let Ok(h) = FindWindowW(CLASS, None) {
                let _ = PostMessageW(Some(h), WM_SECOND_INSTANCE, WPARAM(0), LPARAM(0));
            }
            return 0;
        }
        // Matches the installer's Start-menu shortcut, so notifications are titled "ClipZero".
        // Without that shortcut (a portable or self-built copy) Windows would not show them.
        if crate::update::installed() {
            let _ = windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(&windows::core::HSTRING::from(crate::update::APP_ID));
        }
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            log(format!("Media Foundation unavailable: {e}"));
            return 1;
        }
        let code = match create_app() {
            // Slint's event loop pumps all of this thread's messages, including the tray window's.
            Ok(()) => match slint::run_event_loop_until_quit() {
                Ok(()) => 0,
                Err(e) => {
                    log(format!("event loop failed: {e}"));
                    1
                }
            },
            Err(e) => {
                log(format!("startup failed: {e}"));
                1
            }
        };
        APP.with(|a| {
            if let Some(app) = a.borrow_mut().take() {
                app.shutdown();
            }
        });
        let _ = MFShutdown();
        code
    }
}

/// The ClipZero icon at `size` px in an accent color (index into [`ACCENTS`]), for the tray and notifications.
unsafe fn tray_icon(size: i32, accent: u32) -> windows::core::Result<HICON> {
    unsafe {
        let png = |data| CreateIconFromResourceEx(data, true, 0x0003_0000, size, size, LR_DEFAULTCOLOR);
        // Any failure tinting falls back to the original icon: a missing tint must never stop the app.
        let Some(&rgb) = ACCENTS.get(accent as usize).filter(|_| accent != 0) else { return png(ICON_PNG) };
        let Ok(white) = png(ICON_WHITE_PNG) else { return png(ICON_PNG) };
        let mut info = ICONINFO::default();
        let got = GetIconInfo(white, &mut info);
        let _ = DestroyIcon(white);
        if got.is_err() {
            return png(ICON_PNG);
        }
        let header = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: size, biHeight: -size, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default() };
        let mut bmi = BITMAPINFO { bmiHeader: header, ..Default::default() };
        let mut px = vec![0u8; size as usize * size as usize * 4];
        let dc = GetDC(None);
        let ok = GetDIBits(dc, info.hbmColor, 0, size as u32, Some(px.as_mut_ptr().cast()), &mut bmi, DIB_RGB_COLORS) == size;
        if ok {
            let [_, r, g, b] = rgb.to_be_bytes();
            for p in px.as_chunks_mut::<4>().0 {
                (p[0], p[1], p[2]) = (tint(p[0], b), tint(p[1], g), tint(p[2], r)); // BGRA
            }
            SetDIBits(Some(dc), info.hbmColor, 0, size as u32, px.as_ptr().cast(), &bmi, DIB_RGB_COLORS);
        }
        ReleaseDC(None, dc);
        let icon = if ok { CreateIconIndirect(&info).or_else(|_| png(ICON_PNG)) } else { png(ICON_PNG) };
        let _ = DeleteObject(info.hbmColor.into());
        let _ = DeleteObject(info.hbmMask.into());
        icon
    }
}

/// One channel of a white-on-transparent pixel in color channel `c`: the tray and window icons.
pub(crate) fn tint(v: u8, c: u8) -> u8 {
    (v as u16 * c as u16 / 255) as u8
}

unsafe fn create_app() -> windows::core::Result<()> {
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: instance.into(), lpszClassName: CLASS, ..Default::default() };
        RegisterClassW(&class);
        // A hidden top-level window (not message-only) so it receives TaskbarCreated
        // and can own the tray menu.
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), CLASS, w!("ClipZero"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, Some(instance.into()), None)?;
        MAIN_HWND.store(hwnd.0 as isize, Ordering::Relaxed);

        let (mut settings, settings_error) = Settings::load();
        crate::log::set_debug(settings.developer_mode);
        let small_icon = tray_icon(GetSystemMetrics(SM_CXSMICON), settings.accent)?;
        let large_icon = tray_icon(GetSystemMetrics(SM_CXICON), settings.accent)?;
        // The Run key is the truth at startup: the installer or the user may have changed it.
        if settings_error.is_none() && settings.launch_on_startup != autostart::is_enabled() {
            settings.launch_on_startup = !settings.launch_on_startup;
            let _ = settings.save();
        }
        let event_hook = SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(on_win_event), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS);

        let uploads = Uploads::spawn(app_dir().join("uploads.db"), settings.clone(), |u| {
            let _ = slint::invoke_from_event_loop(move || with_app(move |a| a.on_upload(u)));
        });
        let sharer = crate::share::Sharer::spawn(crate::share::cache_dir(), Duration::from_secs(settings.share_keep_days as u64 * 86_400), |e| {
            let _ = slint::invoke_from_event_loop(move || with_app(move |a| a.on_share(e)));
        });
        let mut app = App {
            sharer,
            share_actions: HashMap::new(),
            next_share: 0,
            hwnd,
            detector: Detector::new(&settings),
            settings,
            rec: None,
            paused: false,
            last_save_request: None,
            small_icon,
            large_icon,
            last_clip: None,
            next_id: 0,
            failures: (0, 0),
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
            event_hook,
            saves: Vec::new(),
            uploads,
            jobs: Vec::new(),
            usage: HashMap::new(),
            upload_waiting: false,
            ui: None,
            problem: None,
            update: None,
            update_status: String::new(),
            update_busy: false,
            update_toast: Default::default(),
            update_timer: slint::Timer::default(),
            notify_timer: slint::Timer::default(),
            recheck: (0, 0),
            recheck_timer: slint::Timer::default(),
            hotkeys_applied: Default::default(),
            follow: Follow::default(),
            desktop_timer: slint::Timer::default(),
        };
        app.sync_desktop_timer();
        app.add_tray_icon();
        app.apply_settings();
        crate::telemetry::set_enabled(app.settings.telemetry);
        crate::telemetry::track_start(&app.settings);
        if app.settings.telemetry && !app.settings.telemetry_notice_shown && crate::telemetry::available() {
            app.notify("Anonymous usage statistics", "ClipZero shares how it is used (no files, games or personal details). See exactly what, or turn it off, in Settings › About.", false);
            app.settings.telemetry_notice_shown = true;
            let _ = app.settings.save();
        }
        app.cleanup_storage();
        log(format!("ClipZero {} started; settings: {}", env!("CARGO_PKG_VERSION"), Settings::path().display()));
        if let Some(e) = settings_error {
            log(&e);
            app.notify("Settings problem", &e, true);
        }
        // Autostart passes --background; a manual launch opens the window.
        if !std::env::args().any(|a| a == "--background") {
            app.show_window(None);
        }
        // Daily update check, the first shortly after startup so it doesn't slow it down.
        app.update_timer.start(slint::TimerMode::Repeated, Duration::from_secs(24 * 3600), || with_app(|a| a.check_for_update(false)));
        slint::Timer::single_shot(Duration::from_secs(20), || with_app(|a| a.check_for_update(false)));
        APP.with(|a| *a.borrow_mut() = Some(app));
        // A game may already be running in the foreground (in desktop mode: recording starts).
        let _ = PostMessageW(Some(hwnd), WM_FOREGROUND, WPARAM(GetForegroundWindow().0 as usize), LPARAM(0));
        Ok(())
    }
}

unsafe extern "system" fn on_win_event(_: HWINEVENTHOOK, _event: u32, hwnd: HWND, id_object: i32, _: i32, _: u32, _: u32) {
    if id_object == OBJID_WINDOW.0 {
        let _ = unsafe { PostMessageW(Some(main_hwnd()), WM_FOREGROUND, WPARAM(hwnd.0 as usize), LPARAM(0)) };
    }
}

unsafe extern "system" fn on_process_exit(pid: *mut c_void, _timed_out: u8) {
    let _ = unsafe { PostMessageW(Some(main_hwnd()), WM_GAME_EXIT, WPARAM(pid as usize), LPARAM(0)) };
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        // The context menu runs a modal loop, so it is shown without holding the app borrow.
        if msg == WM_TRAY && (lparam.0 as u32 & 0xffff) == WM_CONTEXTMENU {
            let menu = APP.with(|a| a.try_borrow().ok().and_then(|a| a.as_ref().map(App::build_menu)));
            if let Some(Ok(menu)) = menu {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let _ = SetForegroundWindow(hwnd);
                let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY, pt.x, pt.y, None, hwnd, None);
                let _ = DestroyMenu(menu);
                let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
                if cmd.0 != 0 {
                    let _ = PostMessageW(Some(hwnd), WM_COMMAND, WPARAM(cmd.0 as usize), LPARAM(0));
                }
            }
            return LRESULT(0);
        }
        let result = APP.with(|a| match a.try_borrow_mut() {
            Ok(mut a) => Ok(a.as_mut().and_then(|app| app.handle(msg, wparam, lparam))),
            Err(_) => Err(()),
        });
        match result {
            Ok(Some(r)) => r,
            // Re-entered while the app is busy (a nested message loop): handle it later.
            Err(()) if (WM_APP..WM_APP + 0x100).contains(&msg) || msg == WM_HOTKEY || msg == WM_COMMAND => {
                let _ = PostMessageW(Some(hwnd), msg, wparam, lparam);
                LRESULT(0)
            }
            _ => {
                if msg == WM_DESTROY {
                    let _ = slint::quit_event_loop();
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
    }
}

fn wide_copy(dst: &mut [u16], s: &str) {
    let n = dst.len() - 1;
    for (d, c) in dst.iter_mut().zip(s.encode_utf16().take(n).chain(std::iter::repeat(0))) {
        *d = c;
    }
}

/// A game's name as its clips folder. Windows drops dots and spaces at the end of a folder's name
/// ("R.E.P.O."), so they go here too: the library would otherwise know the folder by another name.
pub(crate) fn sanitize(name: &str) -> String {
    let s: String = name.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    let s = s.trim_start().trim_end_matches(['.', ' ']);
    if s.is_empty() { "Game".into() } else { s.into() }
}

pub(crate) fn open_in_explorer(path: &Path, select: bool) {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new("explorer.exe");
    if select {
        // Explorer needs the quotes around the path only: std would quote the whole "/select,…" argument.
        cmd.raw_arg(format!("/select,\"{}\"", path.display()));
    } else {
        cmd.arg(path);
    }
    let _ = cmd.spawn();
}

impl App {
    fn handle(&mut self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_TRAY => match lparam.0 as u32 & 0xffff {
                // Left click (or Enter) on the tray icon.
                NIN_SELECT | NIN_KEYSELECT => self.show_window(None),
                NIN_BALLOONUSERCLICK if self.update_toast.get() => self.show_window(Some(0)), // Home shows the update banner
                NIN_BALLOONUSERCLICK => match &self.last_clip {
                    Some(p) => open_in_explorer(p, true),
                    None => self.open_clips_folder(),
                },
                _ => {}
            },
            WM_HOTKEY if wparam.0 == SHOT_HOTKEY_ID as usize => self.save_screenshot(),
            WM_HOTKEY => self.save_clip(),
            WM_COMMAND => self.command(wparam.0 & 0xffff),
            WM_FOREGROUND => self.on_foreground(HWND(wparam.0 as _)),
            WM_GAME_EXIT => self.on_game_exit(wparam.0 as u32),
            WM_SESSION_EVENT => {
                let (id, event) = *unsafe { Box::from_raw(wparam.0 as *mut (u64, SessionEvent)) };
                self.on_session_event(id, event);
            }
            WM_CLIP_DONE => {
                let result = *unsafe { Box::from_raw(wparam.0 as *mut Result<SavedClip, String>) };
                self.on_clip_done(result);
            }
            WM_SHOT_DONE => {
                let result = *unsafe { Box::from_raw(wparam.0 as *mut Result<PathBuf, String>) };
                self.on_shot_done(result);
            }
            WM_SECOND_INSTANCE => self.show_window(None),
            // Monitors added, removed or set to another resolution: the recorded one may be gone.
            WM_DISPLAYCHANGE => {
                if let Some(r) = self.rec.as_ref().filter(|r| r.desktop)
                    && Target::Monitor(r.monitor).monitor_size() != r.size
                {
                    self.restart_desktop("display settings changed");
                }
                return None;
            }
            m if m == self.taskbar_created => self.add_tray_icon(),
            _ => return None,
        }
        Some(LRESULT(0))
    }

    fn command(&mut self, id: usize) {
        match id {
            ID_SAVE => self.save_clip(),
            ID_PAUSE => self.toggle_pause(),
            ID_OPEN => self.show_window(None),
            ID_OPEN_FOLDER => self.open_clips_folder(),
            ID_DESKTOP => {
                let on = !self.settings.desktop_mode;
                self.update_settings(|s| s.desktop_mode = on);
            }
            ID_SETTINGS => self.show_window(Some(PAGE_SETTINGS)),
            ID_STARTUP => {
                let on = !autostart::is_enabled();
                self.update_settings(|s| s.launch_on_startup = on);
            }
            ID_EXIT => unsafe {
                // Remove the icon while the window still exists so it doesn't linger in the tray.
                let _ = Shell_NotifyIconW(NIM_DELETE, &self.icon_data());
                let _ = DestroyWindow(self.hwnd);
            },
            _ => {}
        }
    }

    fn build_menu(&self) -> windows::core::Result<HMENU> {
        unsafe {
            let menu = CreatePopupMenu()?;
            let item = |flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
                let t: Vec<u16> = text.encode_utf16().chain([0]).collect();
                AppendMenuW(menu, flags, id, PCWSTR(t.as_ptr()))
            };
            item(MF_STRING, ID_OPEN, "Open ClipZero")?;
            SetMenuDefaultItem(menu, ID_OPEN as u32, 0)?;
            item(MF_STRING | MF_GRAYED, 0, &self.status())?;
            AppendMenuW(menu, MF_SEPARATOR, 0, None)?;
            let save_flags = if self.rec.is_some() { MF_STRING } else { MF_STRING | MF_GRAYED };
            item(save_flags, ID_SAVE, &format!("Save clip\t{}", self.settings.hotkey))?;
            item(MF_STRING, ID_PAUSE, if self.paused { "Resume recording" } else { "Pause recording" })?;
            let desktop = if self.settings.desktop_mode { MF_STRING | MF_CHECKED } else { MF_STRING };
            item(desktop, ID_DESKTOP, "Record entire desktop")?;
            AppendMenuW(menu, MF_SEPARATOR, 0, None)?;
            item(MF_STRING, ID_OPEN_FOLDER, "Open clips folder")?;
            item(MF_STRING, ID_SETTINGS, "Settings")?;
            let startup = if autostart::is_enabled() { MF_STRING | MF_CHECKED } else { MF_STRING };
            item(startup, ID_STARTUP, "Launch on Windows startup")?;
            AppendMenuW(menu, MF_SEPARATOR, 0, None)?;
            item(MF_STRING, ID_EXIT, "Exit ClipZero")?;
            Ok(menu)
        }
    }

    fn status(&self) -> String {
        match (&self.rec, self.paused) {
            (_, true) => "Paused".into(),
            (Some(r), _) => format!("Recording {}", r.game.name),
            (None, _) if self.settings.desktop_mode => "Not recording".into(),
            (None, _) => "Waiting for a game".into(),
        }
    }

    /// Replaces the settings: saves them and applies what takes effect immediately.
    pub(crate) fn set_settings(&mut self, new: Settings) {
        let new = new.sanitized();
        if new == self.settings {
            return;
        }
        let desktop_changed = new.desktop_mode != self.settings.desktop_mode;
        let session_changed = session_settings(&new) != session_settings(&self.settings);
        let dir_changed = new.clips_dir != self.settings.clips_dir;
        let cleanup_changed = dir_changed || (new.cleanup_gb, new.cleanup_days) != (self.settings.cleanup_gb, self.settings.cleanup_days);
        crate::telemetry::set_enabled(new.telemetry);
        if new.developer_mode != self.settings.developer_mode {
            crate::log::set_debug(new.developer_mode);
            log(format!("developer mode {}", if new.developer_mode { "on" } else { "off" }));
        }
        let accent_changed = new.accent != self.settings.accent;
        self.settings = new;
        self.set_volumes(self.settings.system_volume, self.settings.microphone_volume);
        if accent_changed {
            self.set_tray_icons();
        }
        if cleanup_changed {
            self.cleanup_storage();
        }
        if let Err(e) = self.settings.save() {
            log(format!("could not save settings: {e}"));
            self.notify("Could not save settings", &e.to_string(), true);
        }
        self.detector = Detector::new(&self.settings);
        self.sharer.set_retention(Duration::from_secs(self.settings.share_keep_days as u64 * 86_400));
        self.uploads.send(uploads::Command::Settings(Box::new(self.settings.clone())));
        self.apply_settings();
        if let Some(ui) = &mut self.ui {
            ui.load_settings(&self.settings);
            if dir_changed {
                ui.sync();
            }
        }
        self.sync_desktop_timer();
        if desktop_changed {
            let on = self.settings.desktop_mode;
            log(format!("desktop mode {}", if on { "on" } else { "off" }));
            self.stop_recording(if on { "desktop mode on" } else { "desktop mode off" });
            (self.problem, self.failures) = (None, (0, 0));
            if !on {
                self.notify("Desktop recording off", "ClipZero records games again when they start.", false);
            } else if !self.paused {
                let monitor = self.desktop_reset();
                self.start_desktop(monitor, true);
            }
        } else if self.settings.desktop_mode && session_changed && !self.paused {
            // Desktop recording never ends by itself, so new recording settings apply now.
            self.problem = None;
            self.restart_desktop("recording settings changed");
        }
        if self.settings.desktop_mode {
            return self.update_tooltip();
        }
        // Stop recording a game that was just excluded; start recording one that just became recordable.
        if let Some(r) = &self.rec
            && self.detector.match_window(HWND(r.hwnd as _)).is_none()
        {
            self.stop_recording("no longer selected");
        }
        if self.rec.is_none() {
            self.on_foreground(unsafe { GetForegroundWindow() });
        }
    }

    /// Applies volumes (percent) to the recording and the microphone test at once, without saving
    /// them: called for every step while a slider is dragged.
    pub(crate) fn set_volumes(&self, system: u32, microphone: u32) {
        if let Some(r) = &self.rec {
            r.session.set_volumes(system, microphone);
        }
        if let Some(ui) = &self.ui {
            ui.mic_volume.store(microphone, Ordering::Relaxed);
        }
    }

    /// Desktop mode checks 4 times a second which monitor is in use; otherwise nothing runs.
    fn sync_desktop_timer(&mut self) {
        if !self.settings.desktop_mode {
            self.desktop_timer.stop();
        } else if !self.desktop_timer.running() {
            self.desktop_timer.start(slint::TimerMode::Repeated, Duration::from_millis(250), || with_app(App::desktop_tick));
        }
    }

    /// Desktop mode: forgets which monitor moved last and picks the one in use now: the focused
    /// window's, or the cursor's when nothing is focused.
    fn desktop_reset(&mut self) -> isize {
        let cursor = cursor_monitor();
        let focus = focus_monitor(unsafe { GetForegroundWindow() });
        let game_in_front = self.follow.game_in_front;
        self.follow = Follow { focus: focus.unwrap_or(0), cursor, cursor_new: (cursor, 0), want: focus.unwrap_or(cursor), game_in_front };
        self.follow.want
    }

    /// Desktop mode: follows the user to another monitor (from the timer and on focus changes).
    fn desktop_tick(&mut self) {
        if !self.settings.desktop_mode || self.paused {
            return;
        }
        if self.follow.want == 0 {
            self.desktop_reset();
        }
        let f = &mut self.follow;
        if let Some(m) = focus_monitor(unsafe { GetForegroundWindow() })
            && m != f.focus
        {
            (f.focus, f.want) = (m, m);
        }
        let c = cursor_monitor();
        if c == f.cursor {
            f.cursor_new = (c, 0);
        } else {
            f.cursor_new = (c, if f.cursor_new.0 == c { f.cursor_new.1 + 1 } else { 1 });
            // Two checks in a row (a quarter to half a second), so sweeping across a monitor
            // on the way to another doesn't switch.
            if f.cursor_new.1 >= 2 {
                (f.cursor, f.want) = (c, c);
            }
        }
        let want = f.want;
        match &self.rec {
            Some(r) if r.desktop && r.monitor != want => self.switch_monitor(want),
            // Not after a failure: that waits for the user (resume or a settings change).
            None if self.problem.is_none() => self.start_desktop(want, false),
            _ => {}
        }
    }

    /// Desktop mode: records `monitor` instead. One of the same size takes over the running
    /// session (the replay buffer keeps what it has); another size starts a new session at that
    /// monitor's resolution, so the buffer starts over.
    fn switch_monitor(&mut self, monitor: isize) {
        let Some(r) = self.rec.as_mut() else { return };
        let size = Target::Monitor(monitor).monitor_size();
        if size == r.size && Target::Monitor(r.monitor).monitor_size() == r.size {
            r.session.retarget(Target::Monitor(monitor));
            r.monitor = monitor;
            crate::log::debug(format_args!("desktop: switched to monitor {monitor:#x} ({}x{})", size.0, size.1));
        } else {
            log(format!("desktop: switching to a {}x{} monitor; recording starts over", size.0, size.1));
            self.stop_recording("moved to another monitor");
            self.start_desktop(monitor, false);
        }
    }

    /// Desktop mode: a new session on the monitor in use now (the old one is stopped).
    fn restart_desktop(&mut self, reason: &str) {
        let monitor = self.rec.as_ref().filter(|r| r.desktop && Target::Monitor(r.monitor).monitor_size() == r.size).map(|r| r.monitor);
        self.stop_recording(reason);
        let monitor = monitor.unwrap_or_else(|| self.desktop_reset());
        self.start_desktop(monitor, false);
    }

    /// Storage cleanup (Storage page): moves old clips to the Recycle Bin on a worker thread.
    fn cleanup_storage(&self) {
        static RUNNING: AtomicBool = AtomicBool::new(false);
        // Asked again while running (new limits, another clip): runs once more afterwards.
        static AGAIN: AtomicBool = AtomicBool::new(false);
        let s = &self.settings;
        let (max_bytes, max_age) = (s.cleanup_gb as u64 * 1_000_000_000, s.cleanup_days as i64 * 86_400);
        if max_bytes == 0 && max_age == 0 {
            return;
        }
        if RUNNING.swap(true, Ordering::AcqRel) {
            AGAIN.store(true, Ordering::Release);
            return;
        }
        let dir = s.clips_dir.clone();
        std::thread::spawn(move || {
            let result = crate::library::cleanup(&app_dir().join("library.db"), &dir, max_bytes, max_age);
            RUNNING.store(false, Ordering::Release);
            let _ = slint::invoke_from_event_loop(move || {
                with_app(move |a| {
                    if AGAIN.swap(false, Ordering::AcqRel) {
                        a.cleanup_storage();
                    }
                    match result {
                    Ok(removed) if !removed.is_empty() => {
                        log(format!("storage cleanup moved {} clips to the Recycle Bin", removed.len()));
                        let text = format!("Moved {} old clip{} to the Recycle Bin.", removed.len(), if removed.len() == 1 { "" } else { "s" });
                        match &a.ui {
                            Some(ui) => {
                                ui.sync();
                                ui.toast(&format!("Storage cleanup: {text}"));
                            }
                            None => a.notify("Storage cleanup", &text, false),
                        }
                    }
                    Ok(_) => {}
                    Err(e) => log(format!("storage cleanup failed: {e}")),
                    }
                })
            });
        });
    }

    /// A game is being recorded (in desktop mode: a known game is in front).
    pub(crate) fn gaming(&self) -> bool {
        self.rec.as_ref().is_some_and(|r| !r.desktop || self.follow.game_in_front)
    }

    pub(crate) fn update_settings(&mut self, f: impl FnOnce(&mut Settings)) {
        let mut s = self.settings.clone();
        f(&mut s);
        self.set_settings(s);
    }

    /// While the window records a new hotkey, the current one must not fire.
    pub(crate) fn suspend_hotkey(&self) {
        unsafe {
            let _ = UnregisterHotKey(Some(self.hwnd), HOTKEY_ID);
            let _ = UnregisterHotKey(Some(self.hwnd), SHOT_HOTKEY_ID);
        }
    }

    /// Applies settings that take effect immediately: hotkey and autostart.
    pub(crate) fn apply_settings(&mut self) {
        self.suspend_hotkey();
        let keys = [self.settings.hotkey.clone(), self.settings.screenshot_hotkey.clone()];
        for (i, (id, key)) in [HOTKEY_ID, SHOT_HOTKEY_ID].into_iter().zip(&keys).enumerate() {
            // Every settings change registers the keys again; a problem is told once per key.
            let new = self.hotkeys_applied[i] != *key;
            match hotkey::parse(key) {
                Some((mods, vk)) => {
                    if unsafe { RegisterHotKey(Some(self.hwnd), id, mods, vk) }.is_err() && new {
                        let msg = format!("{key} is already used by another app. Choose another key in Settings.");
                        log(&msg);
                        self.notify("Hotkey unavailable", &msg, true);
                    }
                }
                None if new => self.notify("Invalid hotkey", &format!("\"{key}\" is not a valid hotkey, e.g. \"F8\" or \"Alt+F10\"."), true),
                None => {}
            }
        }
        self.hotkeys_applied = keys;
        if autostart::is_enabled() != self.settings.launch_on_startup
            && let Err(e) = autostart::set(self.settings.launch_on_startup)
        {
            log(format!("could not change startup setting: {e}"));
        }
        self.update_tooltip();
    }

    fn on_foreground(&mut self, hwnd: HWND) {
        if self.paused || hwnd.is_invalid() {
            return;
        }
        if self.settings.desktop_mode {
            // Games aren't recorded on their own, but automatic compression still waits for them.
            let game = self.detector.match_window(hwnd).is_some();
            if game != self.follow.game_in_front {
                self.follow.game_in_front = game;
                if self.rec.is_some() {
                    self.sharer.set_gaming(game);
                }
            }
            return self.desktop_tick();
        }
        self.match_foreground(hwnd);
        // A game's window often comes to the front before it is recordable: still hidden or
        // tiny, or (Java games) before its title is set. No further foreground event follows
        // while it stays in front, so look again a few times. Bounded: 5 checks, 2 s apart.
        if self.rec.is_none() {
            let h = hwnd.0 as isize;
            if self.recheck.0 != h {
                self.recheck = (h, 0);
            }
            if self.recheck.1 < 5 {
                self.recheck.1 += 1;
                self.recheck_timer.start(slint::TimerMode::SingleShot, Duration::from_secs(2), move || {
                    with_app(move |a| {
                        let fg = unsafe { GetForegroundWindow() };
                        if fg.0 as isize == h {
                            a.on_foreground(fg);
                        }
                    })
                });
            }
        }
    }

    fn match_foreground(&mut self, hwnd: HWND) {
        let Some((game, pid)) = self.detector.match_window(hwnd) else { return };
        if let Some(r) = &self.rec {
            if r.pid != pid || r.hwnd == hwnd.0 as isize {
                return; // keep recording the current game
            }
            // Same game, new window: switch only if the captured one is gone (e.g. a
            // launcher or splash replaced by the real game window).
            let old = HWND(r.hwnd as _);
            if unsafe { IsWindow(Some(old)).as_bool() && IsWindowVisible(old).as_bool() } {
                return;
            }
            self.stop_recording("game window changed");
        }
        // Ignore tool windows and tiny dialogs.
        let mut rc = RECT::default();
        let visible = unsafe { IsWindowVisible(hwnd).as_bool() && GetClientRect(hwnd, &mut rc).is_ok() };
        if !visible || rc.right < 320 || rc.bottom < 240 {
            crate::log::debug(format_args!("{}: window not recordable yet (visible {visible}, {}x{})", game.name, rc.right, rc.bottom));
            return;
        }
        self.start_recording(game, pid, hwnd);
    }

    /// Records `hwnd` instead of the current game (picked from the Home page's recording pill).
    /// False if its window can't be recorded yet (minimized, say): then it starts when it is in front.
    pub(crate) fn record_window(&mut self, hwnd: HWND) -> bool {
        if self.rec.as_ref().is_some_and(|r| r.hwnd == hwnd.0 as isize) {
            return true;
        }
        if self.settings.desktop_mode {
            return false; // the Home page doesn't offer it then
        }
        self.stop_recording("switched by the user");
        self.match_foreground(hwnd);
        self.rec.is_some()
    }

    fn start_recording(&mut self, game: Game, pid: u32, hwnd: HWND) {
        let s = &self.settings;
        let target = match s.capture {
            CaptureMode::Window => Target::Window(hwnd.0 as isize),
            CaptureMode::Monitor => Target::Monitor(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }.0 as isize),
        };
        // Watch for the game exiting without polling: a thread-pool wait on its process handle.
        let (process, wait) = unsafe {
            let Ok(process) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
                log(format!("cannot watch {} (pid {pid}); not recording it", game.name));
                return;
            };
            let mut wait = HANDLE::default();
            if RegisterWaitForSingleObject(&mut wait, process, Some(on_process_exit), Some(pid as usize as *const c_void), INFINITE, WT_EXECUTEONLYONCE).is_err() {
                let _ = CloseHandle(process);
                return;
            }
            (process, wait)
        };
        let cfg = self.session_config(target, s.game_audio_only.then_some(pid));
        crate::log::debug(format_args!("session config: {cfg:?}"));
        self.next_id += 1;
        let id = self.next_id;
        let sink: EventSink = Arc::new(move |e| post_boxed(WM_SESSION_EVENT, (id, e)));
        let s = &self.settings;
        log(format!("recording {} (pid {pid}, {:?})", game.name, s.capture));
        let session = Session::start(cfg, sink);
        let body = format!("Press {} to save the last {} seconds.", s.hotkey, s.replay_seconds);
        // Remember where the game lives, so the window can show its icon.
        if let Some(exe) = crate::games::process_path(pid)
            && self.settings.game_paths.get(&game.name) != Some(&exe)
        {
            self.settings.game_paths.insert(game.name.clone(), exe);
            if let Err(e) = self.settings.save() {
                log(format!("could not save settings: {e}"));
            }
            if let Some(ui) = &mut self.ui {
                ui.set_game_paths(&self.settings.game_paths);
            }
        }
        self.rec = Some(Recording { session, game, pid, hwnd: hwnd.0 as isize, process, wait, id, started: Instant::now(), desktop: false, monitor: 0, size: (0, 0) });
        self.sharer.set_gaming(true);
        self.problem = None;
        self.notify(&format!("Recording {}", self.rec.as_ref().unwrap().game.name), &body, false);
        self.update_tooltip();
    }

    /// Desktop mode: records the whole of `monitor`, with every app's sound. `announce` shows
    /// a notification (not on monitor switches and restarts).
    fn start_desktop(&mut self, monitor: isize, announce: bool) {
        let target = Target::Monitor(monitor);
        let cfg = self.session_config(target, None);
        crate::log::debug(format_args!("session config: {cfg:?}"));
        self.next_id += 1;
        let id = self.next_id;
        let sink: EventSink = Arc::new(move |e| post_boxed(WM_SESSION_EVENT, (id, e)));
        let size = target.monitor_size();
        log(format!("recording the desktop (monitor {}x{})", size.0, size.1));
        let session = Session::start(cfg, sink);
        let game = Game { name: DESKTOP.into(), exe: String::new(), title_contains: None };
        self.rec = Some(Recording { session, game, pid: 0, hwnd: 0, process: HANDLE::default(), wait: HANDLE::default(), id, started: Instant::now(), desktop: true, monitor, size });
        self.sharer.set_gaming(self.follow.game_in_front);
        self.problem = None;
        if announce {
            let s = &self.settings;
            self.notify("Recording your desktop", &format!("Press {} to save the last {} seconds of your screen.", s.hotkey, s.replay_seconds), false);
        }
        self.update_tooltip();
    }

    fn session_config(&self, target: Target, game_pid: Option<u32>) -> SessionConfig {
        let s = &self.settings;
        SessionConfig {
            target,
            fps: s.fps,
            bitrate: s.bitrate_mbps * 1_000_000,
            height: s.height,
            replay_seconds: s.replay_seconds,
            system_audio: s.system_audio,
            microphone: s.microphone,
            system_device: s.system_audio_device.clone(),
            microphone_device: s.microphone_device.clone(),
            system_volume: s.system_volume,
            microphone_volume: s.microphone_volume,
            game_pid,
            encoder: s.encoder.clone(),
            codec: s.codec,
            // Developer mode: recording stats every 10 s instead of every minute.
            stats_interval: Duration::from_secs(if s.developer_mode { 10 } else { 60 }),
        }
    }

    fn stop_recording(&mut self, reason: &str) {
        if let Some(r) = self.rec.take() {
            if !r.desktop {
                unsafe {
                    // Blocks until a running callback finishes, so `process` is safe to close.
                    let _ = UnregisterWaitEx(r.wait, Some(INVALID_HANDLE_VALUE));
                    let _ = CloseHandle(r.process);
                }
            }
            r.session.stop();
            self.sharer.set_gaming(false);
            log(format!("stopped recording {} ({reason})", r.game.name));
        }
        self.update_tooltip();
    }

    fn on_game_exit(&mut self, pid: u32) {
        if self.rec.as_ref().is_some_and(|r| r.pid == pid) {
            self.stop_recording("game exited");
            // Another game may be in the foreground already.
            self.on_foreground(unsafe { GetForegroundWindow() });
        }
    }

    fn on_session_event(&mut self, id: u64, event: SessionEvent) {
        let Some(r) = self.rec.as_ref().filter(|r| r.id == id) else { return };
        match event {
            SessionEvent::Started { encoder, width, height } => log(format!("{}: {encoder}, {width}x{height}", r.game.name)),
            SessionEvent::Stats(s) => log(format!("stats: {s}")),
            SessionEvent::Warning(w) => log(format!("warning: {w}")),
            SessionEvent::Notice(title, text) => {
                self.notify(&title, &text, true);
                if let Some(ui) = &self.ui {
                    ui.toast(&text);
                }
            }
            SessionEvent::CaptureClosed if r.desktop => {
                log("desktop: the recorded monitor went away");
                self.restart_desktop("monitor disconnected");
            }
            SessionEvent::Failed(e) if r.desktop => {
                let (monitor, ran) = (r.monitor, r.started.elapsed());
                log(format!("desktop: recording failed: {e}"));
                crate::telemetry::track_error("recording", &e);
                self.stop_recording("failure");
                // Desktop recording runs for days: only failures in a row (within a minute of
                // starting) count towards giving up.
                let streak = if self.failures.0 == 0 && ran < Duration::from_secs(60) { self.failures.1 + 1 } else { 1 };
                self.failures = (0, streak);
                if streak <= 2 {
                    log("restarting recording");
                    self.start_desktop(monitor, false);
                } else {
                    self.notify("Recording stopped", &format!("Desktop: {e}"), true);
                    self.problem = Some("Desktop recording failed".into());
                    self.update_tooltip();
                }
            }
            SessionEvent::CaptureClosed => {
                log(format!("{}: captured window closed", r.game.name));
                // If the game moved to a new window that is already in front, follow it.
                let fg = unsafe { GetForegroundWindow() };
                self.on_foreground(fg);
            }
            SessionEvent::Failed(e) => {
                let (game, pid, hwnd) = (r.game.clone(), r.pid, HWND(r.hwnd as _));
                log(format!("{}: recording failed: {e}", game.name));
                crate::telemetry::track_error("recording", &e);
                self.stop_recording("failure");
                self.failures = if self.failures.0 == pid { (pid, self.failures.1 + 1) } else { (pid, 1) };
                if self.failures.1 <= 2 && unsafe { IsWindow(Some(hwnd)).as_bool() } {
                    log("restarting recording");
                    self.start_recording(game, pid, hwnd);
                } else {
                    self.notify("Recording stopped", &format!("{}: {e}", game.name), true);
                    self.problem = Some(format!("Recording {} failed", game.name));
                    self.update_tooltip();
                }
            }
        }
    }

    pub(crate) fn save_clip(&mut self) {
        crate::log::debug(format_args!("save clip requested (recording: {})", self.rec.is_some()));
        // A double press (or a held key) saves one clip, not two nearly identical ones.
        let now = Instant::now();
        if self.last_save_request.is_some_and(|t| now - t < Duration::from_millis(1500)) {
            return crate::log::debug("save ignored: pressed again within 1.5 s");
        }
        self.last_save_request = Some(now);
        let Some(r) = &self.rec else {
            let why = match (self.paused, self.settings.desktop_mode) {
                (true, _) => "Recording is paused.",
                (_, true) => "Desktop recording isn't running. Check the Home page.",
                _ => "No game detected. You can add games on the Games page.",
            };
            return self.notify("Not recording", why, true);
        };
        let Some(clip) = r.session.clip() else {
            return self.notify("Nothing to save yet", "Recording has only just started.", true);
        };
        let game = r.game.name.clone();
        let dir = self.settings.clips_dir.join(sanitize(&game));
        let base = format!("{} {}", sanitize(&game), timestamp());
        self.saves.retain(|h| !h.is_finished());
        self.saves.push(std::thread::spawn(move || {
            let result = (|| -> Result<SavedClip, Box<dyn std::error::Error + Send + Sync>> {
                std::fs::create_dir_all(&dir)?;
                let path = (1..).map(|i| dir.join(if i == 1 { format!("{base}.mp4") } else { format!("{base} ({i}).mp4") })).find(|p| !p.exists()).unwrap();
                // Write under a temporary name so an interrupted save never leaves a broken .mp4.
                let part = path.with_extension("mp4.part");
                let seconds = mux::write_mp4(&part, &clip).inspect_err(|_| {
                    let _ = std::fs::remove_file(&part);
                })?;
                std::fs::rename(&part, &path)?;
                let bytes = std::fs::metadata(&path)?.len();
                Ok(SavedClip { path, game, seconds, bytes })
            })();
            post_boxed(WM_CLIP_DONE, result.map_err(|e| e.to_string()));
        }));
    }

    /// Saves the game's current frame as a PNG next to its clips.
    pub(crate) fn save_screenshot(&mut self) {
        let Some(r) = &self.rec else {
            let why = match (self.paused, self.settings.desktop_mode) {
                (true, _) => "Recording is paused.",
                (_, true) => "Desktop recording isn't running. Check the Home page.",
                _ => "Screenshots are taken of the game being recorded. No game detected.",
            };
            return self.notify("Not recording", why, true);
        };
        let frame = r.session.screenshot();
        let game = r.game.name.clone();
        let dir = self.settings.clips_dir.join(sanitize(&game));
        let base = format!("{} {}", sanitize(&game), timestamp());
        self.saves.retain(|h| !h.is_finished());
        self.saves.push(std::thread::spawn(move || {
            let result = (|| -> Result<PathBuf, Box<dyn std::error::Error + Send + Sync>> {
                let (w, h, bgra) = frame.recv_timeout(Duration::from_secs(3)).map_err(|_| "the recording stopped")??;
                std::fs::create_dir_all(&dir)?;
                let path = (1..).map(|i| dir.join(if i == 1 { format!("{base}.png") } else { format!("{base} ({i}).png") })).find(|p| !p.exists()).unwrap();
                let part = path.with_extension("png.part");
                write_png(&part, w, h, &bgra).inspect_err(|_| {
                    let _ = std::fs::remove_file(&part);
                })?;
                std::fs::rename(&part, &path)?;
                Ok(path)
            })();
            post_boxed(WM_SHOT_DONE, result.map_err(|e| e.to_string()));
        }));
    }

    fn on_shot_done(&mut self, result: Result<PathBuf, String>) {
        match result {
            Ok(path) => {
                log(format!("saved screenshot {}", path.display()));
                crate::telemetry::track("screenshot_saved", serde_json::json!({}));
                if self.settings.save_sound {
                    chime();
                }
                let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                self.notify("Screenshot saved", &format!("{name}\nClick to show in folder."), false);
                if let Some(ui) = &self.ui {
                    ui.highlight(&path);
                    ui.sync(); // screenshots are in the library too
                    ui.toast("Screenshot saved");
                }
                self.last_clip = Some(path); // what clicking the notification shows
            }
            Err(e) => {
                log(format!("screenshot failed: {e}"));
                crate::telemetry::track_error("screenshot", &e);
                self.notify("Could not save screenshot", &e, true);
            }
        }
    }

    fn on_clip_done(&mut self, result: Result<SavedClip, String>) {
        match result {
            Ok(c) => {
                log(format!("saved {} ({:.1} s, {} bytes)", c.path.display(), c.seconds, c.bytes));
                crate::telemetry::track("clip_saved", serde_json::json!({ "seconds": c.seconds.round() }));
                let body = format!("{} · {:.0} s · {:.1} MB\nClick to show in folder.", c.game, c.seconds, c.bytes as f64 / 1048576.0);
                if self.settings.auto_upload {
                    self.upload(&c.path);
                }
                if self.settings.share_auto {
                    self.prepare_share(&c.path);
                }
                self.last_clip = Some(c.path);
                if self.settings.save_sound {
                    chime();
                }
                self.notify("Clip saved", &body, false);
                self.cleanup_storage();
                if let Some(ui) = &self.ui {
                    if let Some(p) = &self.last_clip {
                        ui.highlight(p);
                    }
                    ui.sync();
                    ui.toast(&format!("Clip saved: {} · {:.0} s", c.game, c.seconds));
                }
            }
            Err(e) => {
                log(format!("saving clip failed: {e}"));
                crate::telemetry::track_error("clip", &e);
                self.notify("Could not save clip", &e, true);
            }
        }
    }

    /// Queues a clip for every enabled provider. Returns false when there is none.
    pub(crate) fn upload(&self, path: &std::path::Path) -> bool {
        let any = self.settings.providers.iter().any(|p| p.enabled);
        if any {
            self.uploads.send(uploads::Command::Enqueue(path.to_path_buf()));
        }
        any
    }

    fn on_upload(&mut self, u: uploads::Update) {
        use uploads::Update;
        let name = |p: &std::path::Path| p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        match u {
            Update::Jobs(jobs) => self.jobs = jobs,
            Update::Progress { id, sent } => {
                if let Some(j) = self.jobs.iter_mut().find(|j| j.id == id) {
                    j.sent = sent;
                }
            }
            Update::Waiting(w) => self.upload_waiting = w,
            Update::Uploaded { path, provider } => {
                crate::telemetry::track("clip_uploaded", serde_json::json!({}));
                self.notify("Clip uploaded", &format!("{} → {provider}", name(&path)), false);
                if let Some(ui) = &self.ui {
                    ui.toast(&format!("Uploaded {} to {provider}", name(&path)));
                }
            }
            Update::Failed { path, provider, error } => {
                self.notify("Upload failed", &format!("{} → {provider}: {error}", name(&path)), false);
            }
            Update::Recycled(_) => {
                if let Some(ui) = &self.ui {
                    ui.sync();
                }
            }
            Update::Link(link) => {
                if let Some(ui) = &self.ui {
                    ui.copy_link(link);
                }
                return;
            }
            Update::Usage(usage) => self.usage = usage.into_iter().collect(),
        }
        if let Some(ui) = &self.ui {
            ui.show_uploads(&self.settings, &self.jobs, &self.usage, self.upload_waiting);
        }
    }

    /// Looks for a new version in the background. `manual`: asked from Settings, so report
    /// "up to date" and errors, and check even if automatic checks are off.
    pub(crate) fn check_for_update(&mut self, manual: bool) {
        if self.update_busy || (!manual && !self.settings.check_updates) {
            return;
        }
        self.update_busy = true;
        if manual {
            self.update_status = "Checking for updates…".into();
        }
        self.show_update();
        std::thread::spawn(move || {
            let result = crate::update::check().map_err(|e| e.to_string());
            let _ = slint::invoke_from_event_loop(move || with_app(move |a| a.on_update_checked(result, manual)));
        });
    }

    fn on_update_checked(&mut self, result: Result<Option<crate::update::Update>, String>, manual: bool) {
        self.update_busy = false;
        match result {
            Ok(Some(u)) => {
                self.update_status = format!("ClipZero {} is available.", u.version);
                if self.settings.update_notified != u.version {
                    log(format!("update available: {}", u.version));
                    self.notify(&format!("ClipZero {} is available", u.version), "Click to see what's new and update.", false);
                    self.update_toast.set(true);
                    let v = u.version.clone();
                    self.update_settings(|s| s.update_notified = v);
                }
                self.update = Some(u);
            }
            Ok(None) => {
                self.update = None;
                self.update_status = if manual { format!("ClipZero {} is up to date.", env!("CARGO_PKG_VERSION")) } else { String::new() };
            }
            Err(e) => {
                log(format!("update check failed: {e}"));
                self.update_status = if manual { format!("Couldn't check for updates: {e}") } else { String::new() };
            }
        }
        self.show_update();
    }

    /// Downloads and runs the installer, then exits so it can replace ClipZero.
    pub(crate) fn install_update(&mut self) {
        let Some(u) = self.update.clone() else { return };
        if self.update_busy {
            return;
        }
        if !crate::update::installed() {
            // A portable or self-built copy: the installer would put a second copy elsewhere.
            crate::cloud::http::open_browser(if u.page.is_empty() { &u.url } else { &u.page });
            return;
        }
        if self.rec.is_some() {
            self.update_status = if self.settings.desktop_mode { "Pause recording to install the update." } else { "Updates install when no game is being recorded." }.into();
            return self.show_update();
        }
        self.update_busy = true;
        self.update_status = "Downloading the update…".into();
        self.show_update();
        std::thread::spawn(move || {
            let mut last = 0;
            let result = crate::update::download(&u, &mut |done, total| {
                let pct = (done * 100).checked_div(total).unwrap_or(0);
                if pct >= last + 5 {
                    last = pct;
                    let _ = slint::invoke_from_event_loop(move || {
                        with_app(move |a| {
                            a.update_status = format!("Downloading the update… {pct}%");
                            a.show_update();
                        })
                    });
                }
                true
            });
            let result = result.and_then(|path| crate::update::install(&path)).map_err(|e| e.to_string());
            let _ = slint::invoke_from_event_loop(move || {
                with_app(move |a| match result {
                    Ok(()) => {
                        log(format!("installing update {}", u.version));
                        a.command(ID_EXIT);
                    }
                    Err(e) => {
                        log(format!("update failed: {e}"));
                        a.update_busy = false;
                        a.update_status = format!("Update failed: {e}");
                        a.show_update();
                    }
                })
            });
        });
    }

    fn show_update(&self) {
        if let Some(ui) = &self.ui {
            ui.show_update(self.update.as_ref().map(|u| u.version.as_str()), self.update.as_ref().map_or("", |u| u.notes.as_str()), &self.update_status, self.update_busy);
        }
    }

    /// Opens the main window (on `page`, if given) or brings it to the front.
    fn show_window(&mut self, page: Option<i32>) {
        if self.ui.is_none() {
            match crate::ui::Ui::new(&self.settings) {
                Ok(ui) => {
                    ui.window.window().on_close_requested(|| {
                        // Dropped outside this callback: the window is still being used here.
                        slint::Timer::single_shot(Duration::ZERO, || with_app(App::on_window_closed));
                        slint::CloseRequestResponse::HideWindow
                    });
                    ui.show_uploads(&self.settings, &self.jobs, &self.usage, self.upload_waiting);
                    self.ui = Some(ui);
                    self.show_update();
                    // Once per run, when the window first opens: clips in other clipping apps to move over?
                    static IMPORT_CHECK: std::sync::Once = std::sync::Once::new();
                    IMPORT_CHECK.call_once(|| crate::ui::look_for_imports(&self.settings, false));
                }
                Err(e) => return log(format!("cannot open window: {e}")),
            }
        }
        self.update_tooltip();
        self.ui.as_ref().unwrap().show(page);
        self.set_taskbar_icon();
        // At startup winit creates the window only once the event loop runs (as in `Ui::show`).
        slint::Timer::single_shot(Duration::from_millis(150), || with_app(|a| a.set_taskbar_icon()));
    }

    /// The taskbar shows the window's big icon, which winit leaves unset (Slint's icon becomes
    /// only the small, title-bar one), so Windows falls back to the exe's yellow icon.
    fn set_taskbar_icon(&self) {
        if let Some(h) = self.ui.as_ref().and_then(|ui| crate::ui::hwnd(&ui.window)) {
            unsafe { SendMessageW(h, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(self.large_icon.0 as isize))) };
        }
    }

    fn on_window_closed(&mut self) {
        self.ui = None;
        if !self.settings.close_hint_shown {
            self.notify("ClipZero is still running", "It keeps recording games from the system tray. Exit it from the tray menu.", false);
            self.update_settings(|s| s.close_hint_shown = true);
        }
    }

    pub(crate) fn open_clips_folder(&self) {
        let _ = std::fs::create_dir_all(&self.settings.clips_dir);
        open_in_explorer(&self.settings.clips_dir, false);
    }

    fn icon_data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: self.hwnd, uID: 1, ..Default::default() }
    }

    /// Recolors the tray and notification icons after the accent changed.
    fn set_tray_icons(&mut self) {
        let accent = self.settings.accent;
        let icons = unsafe { (tray_icon(GetSystemMetrics(SM_CXSMICON), accent), tray_icon(GetSystemMetrics(SM_CXICON), accent)) };
        let (small, large) = match icons {
            (Ok(s), Ok(l)) => (s, l),
            (s, l) => {
                for icon in [s, l].into_iter().flatten() {
                    let _ = unsafe { DestroyIcon(icon) };
                }
                return;
            }
        };
        let old = [std::mem::replace(&mut self.small_icon, small), std::mem::replace(&mut self.large_icon, large)];
        self.set_taskbar_icon(); // before the old icon it uses is destroyed
        let mut nid = self.icon_data();
        nid.uFlags = NIF_ICON;
        nid.hIcon = small;
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            for icon in old {
                let _ = DestroyIcon(icon);
            }
        }
    }

    fn add_tray_icon(&self) {
        let mut nid = self.icon_data();
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY;
        nid.hIcon = self.small_icon;
        wide_copy(&mut nid.szTip, &format!("ClipZero – {}", self.status()));
        nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        unsafe {
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
        }
    }

    /// Pauses recording (the buffer is dropped) or resumes it for the game in front (or the desktop).
    pub(crate) fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        if self.paused {
            self.stop_recording("paused");
        } else if self.settings.desktop_mode {
            (self.problem, self.failures) = (None, (0, 0));
            let monitor = self.desktop_reset();
            self.start_desktop(monitor, true);
        } else {
            self.on_foreground(unsafe { GetForegroundWindow() });
        }
        self.update_tooltip();
    }

    /// Shows the current status in the tray tooltip and the window.
    fn update_tooltip(&self) {
        if let Some(ui) = &self.ui {
            let (kind, detail) = match (&self.rec, self.paused, &self.problem) {
                (_, true, _) => (2, "Resume from Home or the tray".to_string()),
                (Some(_), ..) => (1, format!("Press {} to clip", self.settings.hotkey)),
                (None, _, Some(p)) => (3, p.clone()),
                (None, ..) if self.settings.desktop_mode => (0, "Desktop recording is starting".to_string()),
                (None, ..) => (0, "Start a game to record".to_string()),
            };
            ui.set_status(kind, &self.status(), &detail, self.rec.as_ref().filter(|_| !self.paused).map(|r| (r.game.name.as_str(), r.started)));
        }
        let mut nid = self.icon_data();
        nid.uFlags = NIF_TIP | NIF_SHOWTIP;
        wide_copy(&mut nid.szTip, &format!("ClipZero – {}", self.status()));
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
    }

    /// Shows a Windows notification from the tray icon. Errors are shown even
    /// when notifications are turned off.
    pub(crate) fn notify(&self, title: &str, text: &str, important: bool) {
        if !self.settings.notifications && !important {
            return;
        }
        self.update_toast.set(false);
        let mut nid = self.icon_data();
        nid.uFlags = NIF_INFO;
        wide_copy(&mut nid.szInfoTitle, title);
        wide_copy(&mut nid.szInfo, text);
        nid.dwInfoFlags = NIIF_USER | NIIF_LARGE_ICON | NIIF_NOSOUND;
        nid.hBalloonIcon = self.large_icon;
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
        // Windows keeps a hovered or clicked notification on screen; an empty one removes it.
        let hwnd = self.hwnd.0 as isize;
        let secs = if important { 10 } else { 5 };
        self.notify_timer.start(slint::TimerMode::SingleShot, Duration::from_secs(secs), move || {
            let mut nid = NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: HWND(hwnd as _), uID: 1, uFlags: NIF_INFO, ..Default::default() };
            nid.szInfo[0] = 0;
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
        });
    }

    fn shutdown(mut self) {
        self.stop_recording("exit");
        for save in self.saves.drain(..) {
            let _ = save.join();
        }
        unsafe {
            let _ = UnhookWinEvent(self.event_hook);
            let _ = UnregisterHotKey(Some(self.hwnd), HOTKEY_ID);
            let _ = UnregisterHotKey(Some(self.hwnd), SHOT_HOTKEY_ID);
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.icon_data());
            let _ = DestroyIcon(self.small_icon);
            let _ = DestroyIcon(self.large_icon);
        }
        log("ClipZero exited");
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize;

    #[test]
    fn folder_names_match_what_windows_creates() {
        assert_eq!(sanitize("R.E.P.O."), "R.E.P.O");
        assert_eq!(sanitize(" Halo: Reach "), "Halo_ Reach");
        assert_eq!(sanitize("..."), "Game");
        let dir = std::env::temp_dir().join(format!("clipzero_names_{}", std::process::id()));
        std::fs::create_dir_all(dir.join(sanitize("R.E.P.O."))).unwrap();
        let made = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().file_name();
        assert_eq!(made.to_string_lossy(), sanitize("R.E.P.O."));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
