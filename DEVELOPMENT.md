# ClipZero development log

Tracks completed work, architecture decisions, known issues and next tasks.
Update it in the same commit as the change it describes.

## Roadmap

| # | Milestone | Status |
|---|-----------|--------|
| 1 | Environment setup and project scaffolding | **Done** |
| 2 | Hardware-accelerated recording proof of concept | **Done** |
| 3 | Rolling replay buffer, audio, global hotkey | **Done** |
| 4 | Automatic game detection + window capture | **Done** |
| 5 | System tray, background operation, autostart, notifications | **Done** |
| 6 | Desktop UI (Slint) and clip library (SQLite, thumbnails) | **Done** |
| 7 | Playback and trimming | Next |
| 8 | Storage providers (local, S3-compatible/R2/B2, Google Drive) | Planned |
| 9 | Performance optimization and compatibility testing | Planned |
| 10 | Windows installer and release builds | Planned |

## What works today

**`clipzero.exe`**, the tray app with its main window (`src/app.rs`, `src/ui.rs`, `ui/*.slint`):
- Single instance. A second launch tells the running one to open its window, then exits. A manual launch opens the window; autostart (`--background`) does not.
- **Main window** (Slint, software renderer), styled after `docs/ui-concept.webp`. It is created when opened and dropped when closed, so a closed window costs no rendering and its memory is freed; ClipZero keeps running in the tray (a one-time notification says so). One event loop (Slint's) also dispatches the tray window's messages, so nothing else changed in the app's threading. Pages:
  - **Home**: recording pill with elapsed time, Quick Clip, totals (clips, size, length, quality) and the two newest rows of clips.
  - **Library**: all clips with thumbnails, title, age, size, length. Search (title or game), filter by game and age, sort by date/size/length. Per-clip menu: open (default player), show in folder, rename, move to Recycle Bin. The grid is a virtualized list of rows: only visible cards are built, and thumbnails load on demand into a 120-entry LRU cache.
  - **Games**: built-in and custom games with an on/off switch each (off = `excluded_games`); *Add game…* picks an `.exe` and names it from its version info.
  - **Settings**: recording (resolution, fps, clip length with its RAM estimate, bitrate, encoder from the installed hardware H.264 MFTs, capture mode), audio (tracks on/off, output and microphone device), game detection, Quick Clip hotkey (press-to-record, with the global hotkey suspended while recording it), startup, notifications, clips folder, About (incl. `AboutSlint`, required by Slint's royalty-free license).
  - **Storage**: clips total, drive free space, space per game; a note that cloud uploads are not available yet.
- **Clip library** (`src/library.rs`): a worker thread that indexes the clips folder (and its game subfolders) into SQLite (`%APPDATA%\ClipZero\library.db`). Only new or changed files (by size and mtime) have their MP4 header read; vanished files are dropped. It also renames clips and moves them to the Recycle Bin (`SHFileOperationW` + `FOF_ALLOWUNDO`). The folder is rescanned when the window opens, after each save, rename or delete, and when the clips folder changes.
- **Thumbnails**: Windows' own thumbnails (`IShellItemImageFactory`, i.e. Explorer's thumbnail cache), fetched on a background thread.
- **Game detection** (`src/games.rs`): a `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` hook resolves the foreground window's executable and matches it against `src/games.json` plus the user's `custom_games`, minus `excluded_games`. Optional window-title match covers generic executables such as `javaw.exe` for Minecraft. Tool windows and windows smaller than 320×240 are ignored.
- **Game exit**: a thread-pool wait (`RegisterWaitForSingleObject`) on the game's process handle stops the session and frees the buffer. No polling.
- **Recording session** (`src/session.rs`) per game. It captures the game window (or its monitor, if `capture: "monitor"`) at the monitor's resolution, optionally scaled to `height`. The window is letterboxed and resizes are followed. If the captured window closes and the same game has a new window in front (launcher or splash → game), recording follows it. After a video-pipeline failure, it restarts up to twice, then shows a notification.
- **Replay buffer** (`src/replay.rs`): a bounded ring of compressed packets. It always starts on a keyframe and holds between `replay_seconds` and `replay_seconds` + one GOP (1 s). If an encoder ignores the GOP setting, a keyframe is forced after 2 s without one, and the ring is hard-capped at 2× `replay_seconds`, so memory stays bounded either way.
- **Audio** (`src/audio.rs`): system audio (WASAPI loopback of an output device) and an optional microphone, each on its own AAC-LC track (48 kHz stereo, 192 kbps). Either follows the Windows default device or uses a chosen one. The stream stays continuous on the session clock: silence fills gaps, and drift beyond 40 ms is corrected against WASAPI's QPC timestamps. Lost or changed default devices are re-opened; an unplugged chosen device records silence until it is back.
- **Global hotkey** (`RegisterHotKey`, default F8, `src/hotkey.rs`) and the tray "Save clip" item mux the buffer to `clips_dir\<Game>\<Game> <date time>.mp4` on a background thread. The file is written as `.mp4.part` and renamed when complete, and Exit waits for pending saves, so a clip saved just before quitting is kept. A notification shows game, length and size; clicking it opens the clip in Explorer.
- **Tray**: left click opens the window. Menu: open, status, save clip, pause/resume, open clips folder, settings, launch on Windows startup (HKCU Run key, `src/autostart.rs`), exit. The tray icon is re-added if Explorer restarts (`TaskbarCreated`).
- **Settings** (`src/settings.rs`): `%APPDATA%\ClipZero\settings.json`, created with defaults on first run, written by the Settings and Games pages. Partial or old files are filled with defaults and values are clamped. A broken file is never overwritten: defaults are used and a notification explains the problem. A UTF-8 BOM is accepted.
- **Log**: `%APPDATA%\ClipZero\clipzero.log` (local, 1 MB rollover), with session start/stop, encoder choice, warnings, saves and a diagnostics line every 60 s (CPU, RAM, dropped frames, buffer seconds/MB). Panics are logged.

**`clipzero-record.exe`** (`src/bin/clipzero-record.rs`): runs one full session on the primary monitor for N seconds, prints diagnostics every second and saves the buffer. Used by `scripts/bench.ps1`.

Not implemented yet (do not assume otherwise): built-in playback, trimming, cloud storage and uploads, storage limits/auto-cleanup, HEVC/AV1, pausing from the window (tray only).

## Verification

All on the machine below. Test content came from FFmpeg (flash + beep at the same instant every second). ffplay played it as a stand-in "game".

| Check | Result |
|-------|--------|
| Unit tests (`cargo test`) | 13 pass: NAL/AVCC conversion, multi-track MP4 round-trip, ring-buffer bounds (incl. empty buffer, audio before first frame, no further keyframes), audio drift correction branches, real AAC encoder frame count/timing, settings parsing (partial file, clamping, BOM, broken file untouched), hotkey parsing, game matching, library index (scan, skip broken/non-MP4 files, rename, forget deleted, folder change), clip titles/formatting, hotkey capture from key presses |
| Window, driven through UI Automation (no mouse/keyboard) | 20 checks pass: window opens on launch; game switch writes/removes the exclusion; fps dropdown and mic switch save `settings.json`; search narrows 6 → 1 and back; rename renames the file and the card; delete moves the file to the Recycle Bin and removes the card; closing destroys the window but not the app; tray Open reopens it; Exit quits |
| Library at scale | 300 clips: first scan shown in 0.6 s, cached index in 0.3 s; only the 6 visible cards are built; 20 MB private memory with the Library open |
| Replay length | 8 s buffer → 8.10 s clip; 10 s buffer → 10.8 s clip (always within [X, X+1 s]) |
| Audio tracks | system track carries the test tone (−3 dB mean); mic track has room noise (−50 dB, not digital silence); no dropouts (`silencedetect`) |
| A/V sync, monitor capture | mean −1 ms over 10 flash/beep pairs, spread ±32 ms (≈2 frames, includes ffplay's own jitter) |
| A/V sync, window capture incl. mid-clip window resize | mean +3 ms over 11 pairs, spread −15…+17 ms |
| App end-to-end (`scripts/smoke-app.ps1`) | detection → recording → F8 save → notification → second launch opens the window, which shows "Recording · Smoke Test" and the new clip → game exit stops recording and the window shows "Not recording" → clean shutdown via tray Exit |
| Save then Exit in the same instant | 30.7 s clip written completely, no `.part` left, decodes clean |
| Window resize mid-recording | followed; output stays 1920×1200, window letterboxed |
| Autostart | toggling writes/removes the HKCU Run value and updates settings |
| Long run, bounded memory | app recording a looping 60 fps window for 3.5 min, 30 s buffer: private memory 253.9 MB at 1, 2 and 3 min (flat), buffer steady at 31.0 s / 74.6 MB, 0 of 10,801 frames dropped, CPU 0.8–1.0% |
| All clips | decode clean with `ffmpeg -f null` |

**Not verified (no way to trigger here):** recovery from audio device unplug or default-device switch, recovery from GPU device loss, the forced-keyframe path (Intel honours the GOP), NVIDIA/AMD encoders, real games (anti-cheat, exclusive fullscreen), Windows 10.

## Benchmarks

Machine: Intel Core Ultra 9 285H, Intel Arc 140T iGPU (driver 32.0.101.8132),
32 GB RAM, Windows 11. Encoder: *Intel Quick Sync Video H.264 Encoder MFT*.
Release build, 60 fps, 20 Mbps CBR.

| Run | Frames | Dropped | CPU (whole machine) | Private memory | GPU engines (avg) |
|-----|--------|---------|---------------------|----------------|-------------------|
| M2 PoC: video only, 1920×1200, 30 s | 1800 | 0 | ~0.7% (peak 1.27%) | ~150 MB + whole recording | — |
| M2 PoC: scaled to 1728×1080, 20 s | 1200 | 0 | ~0.6% (peak 1.19%) | — | video encode* 15%, video processing 18%, 3D 8% |
| M3 session: 1920×1200 + system-audio AAC track, 30 s buffer (`bench.ps1 -Load`) | 1805 in clip | 0 | ~0.6% | 263 MB with a full 30 s buffer (74 MB) | video encode* 18%, video processing 17%, 3D 8% |
| M5 app soak: window capture, 3.5 min (above) | 10,801 encoded | 0 | 0.8–1.0% | 253.9 MB, flat | — |

Main window (M6), app not recording: 3 MB private before the window is first
opened, 20 MB with it open (Library with thumbnails, 6 or 300 clips), 11–12 MB
after closing it. The OpenGL renderer (femtovg) was measured too: +61 MB, not
released after closing (see ADR-11).

CPU is a percentage of the whole machine (Task Manager's scale). \* Intel runs its encoder on the media engine that Windows labels "Video Decode".

Still to benchmark: with a GPU-heavy game running, on NVIDIA and AMD, at 1440p/4K, 120+ fps.

## Architecture decisions

**ADR-1: Talk to Windows APIs directly through the `windows` crate (0.101) instead of using `windows-capture`.**
`windows-capture` 2.0.1 was evaluated. It creates its D3D11 device without
`D3D11_CREATE_DEVICE_VIDEO_SUPPORT`, which the video processor and Media
Foundation GPU encoding need. Its encoder (WinRT `MediaTranscoder`) also writes
finished files only, but a replay buffer needs individual compressed packets.

**ADR-2: Hardware encoding through Media Foundation encoder MFTs, not vendor SDKs or FFmpeg.**
NVIDIA, AMD and Intel each ship a hardware H.264 MFT with their drivers, so one
code path with no extra DLLs covers NVENC, AMF and Quick Sync. Frames go in as
D3D11 surfaces. Revisit if an MFT proves limiting, e.g. lacking HEVC/AV1
options or quality controls.

**ADR-3: Constant frame rate driven by the video thread, on a clock shared with audio.**
WGC only delivers frames when content changes. The video thread samples the
latest captured texture on a fixed clock that starts at session start (t0).
Audio timestamps are WASAPI QPC positions relative to the same t0. Late ticks
are counted as dropped and the timestamps jump, so wall-clock sync is kept.

**ADR-4: No B-frames, 1 s GOP.**
With no B-frames, PTS = DTS, which keeps muxing, the ring and trimming copy-only.
A 1 s GOP bounds the extra length of a saved clip and the granularity of future cuts.

**ADR-5: `mp4` crate (MIT) for muxing, not `muxide`.**
`muxide` supports only one audio track; game audio and microphone need two.

**ADR-6: One crate (library plus two binaries), one module per subsystem.**
Split into a workspace only if build times or reuse demand it.

**ADR-7: Replay buffer in RAM (compressed), not on disk.**
At 20 Mbps, 30 s is about 75 MB of compressed data with no disk I/O while
gaming. Packet data is `Arc<[u8]>`, so saving snapshots the ring without
copying and muxes on a background thread. A disk-backed buffer, for very long
buffers or a user-chosen "buffer location", can be added behind `Replay` if
needed.

**ADR-8: Plain Win32 for the tray, hotkey and notifications, instead of `tray-icon`/`global-hotkey`.**
All of them need a message loop on one thread anyway. Using
`Shell_NotifyIcon` directly gives notification balloons (shown as Windows
toasts) for free; `tray-icon` doesn't offer those. It also lets the hotkey,
foreground hook, tray and worker messages share one loop with no extra
dependencies. Cost: about 150 lines of Win32 in `app.rs`.

**ADR-9: Window capture by default; output at monitor resolution.**
Window capture keeps other windows (chats, browser) out of clips. Recording at
the monitor's size gives a stable output size when a game switches between a
splash screen, windowed and fullscreen. `capture: "monitor"` is the fallback
for titles WGC can't capture as a window.

**ADR-10: Game list is a static JSON file in the repo, plus user entries.**
There is no hosted game database (no backend), and the list is reviewable in
pull requests. Detection never touches the game process beyond reading its
executable path.

**ADR-11: Slint 1.19 with the software renderer, under its royalty-free license.**
Measured on the target machine with the same window: femtovg (OpenGL) added
61 MB private memory that stayed after the window closed (the GL driver stays
loaded); the software renderer added 6 MB and needs no GPU context, so it never
competes with the game for the GPU. Only `renderer-software` and the winit
backend are compiled in. Slint is GPLv3 / royalty-free / commercial; the
royalty-free desktop license keeps ClipZero's code MIT and requires the
`AboutSlint` widget in an About screen (Settings › About). The window runs on
Slint's event loop, which also dispatches the tray window's Win32 messages, so
the app keeps one UI thread. Window callbacks reach the app through
`app::with_app`, which defers the call if the app is busy in a nested loop.

**ADR-12: SQLite index for metadata only; thumbnails from the Windows shell.**
The plan was MF decode → JPEG cache. `IShellItemImageFactory` returns the same
thumbnail Explorer shows, from Windows' existing thumbnail cache, in ~40 lines
and with no cache of our own to manage. The index (`rusqlite`, bundled) stores
path, game, dates, size, duration and resolution, so reopening the library does
not reread every MP4 header; it will also hold upload state in M8. The clips
folder stays the source of truth.

**ADR-13: The window is dropped when closed, not hidden.** Recreating it takes
well under a second and frees its models, thumbnails and renderer buffers.
Library and thumbnail threads live with the window and end with it.

**Still planned, evaluated when their milestone starts:** `keyring` (Windows
Credential Manager), S3 signing for R2/B2/S3, Google Drive REST, playback
(Media Foundation → D3D11 texture shown in Slint).

## Known issues and limitations

- **Notifications are titled "clipzero.exe"**, because Windows names toasts after the app's Start-menu shortcut and AppUserModelID. The installer (M10) will add both.
- **Exclusive-fullscreen games** that bypass DWM may capture as black in window mode. Workaround: `"capture": "monitor"`. Not seen yet, because no real game has been tested.
- **The global hotkey is swallowed system-wide**: the game no longer receives F8. This is inherent to `RegisterHotKey`; change `hotkey` if a game needs the key.
- **Default-device changes** are detected by a 2 s check (`shortcut:` in `audio.rs`), so up to 2 s may come from the old device.
- **Settings take effect for the next recording** (resolution, fps, clip length, bitrate, encoder, capture, audio); a running recording keeps its settings. Hand edits to `settings.json` are read at startup.
- **The library sees outside changes when it rescans** (window opened, clip saved/renamed/deleted, folder changed), not live while the window stays open.
- **Thumbnails depend on Windows thumbnails.** With Explorer set to "always show icons, never thumbnails", or for files Windows cannot decode, cards show a dark placeholder. Windows picks the thumbnail frame.
- **Hotkey capture** accepts F1–F24, Insert/Delete/Home/End/PageUp/PageDown/Pause, and letters/digits only with Ctrl, Alt or Win. Shifted symbols and PrintScreen cannot be recorded (PrintScreen can still be set in `settings.json`).
- **Software rendering cost:** scrolling a large library repaints on the CPU; fine at 1080p/1440p in testing, not yet measured on 4K.
- **AAC encoder priming** shifts audio by about 20 ms; this is inside the measured sync spread.
- **NV12 input slots are reused round-robin (8 slots)**, assuming the encoder holds fewer than 8 inputs (`shortcut:` in `encoder.rs`). The fix if corruption ever appears: `IMFTrackedSample`.
- **About 150 MB private memory once recording**, mostly the D3D11/Media Foundation/Intel MFT runtime and GPU allocations (an iGPU uses system RAM). The ring adds bitrate × (buffer + 1 s). To investigate in M9.
- **The video processor uses ~18% of the iGPU's video-processing engine** for BGRA→NV12 conversion; a compute shader may be cheaper (M9).
- **Colour metadata:** Intel's MFT writes no BT.709 VUI (`color_space=unknown`). Players assume BT.709 for HD, which matches what we encode.
- **H.264 level limits:** monitors above 4096 px wide, e.g. 5120×1440, likely need `height` set or HEVC (planned).
- The built-in game executable names come from common knowledge and are **not individually verified**. Corrections are welcome.

## Next tasks (milestone 7)

1. In-app playback: Media Foundation source reader (hardware decode) → D3D11 texture → Slint image, with play/pause, seek and per-track audio (game/mic) mute.
2. Trimming without re-encoding: cut at keyframes (1 s GOP) using the existing MP4 writer; optional precise cut by re-encoding only the first GOP.
3. Clip details: resolution, fps, tracks, file location.
4. Pause/resume recording from the window.
