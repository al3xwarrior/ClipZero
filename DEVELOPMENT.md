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
| 7 | Playback and trimming | **Done** |
| 8 | Storage providers (local, S3-compatible/R2/B2, Google Drive) | **Done** (Google Drive not yet verified against Google, see Verification) |
| 9 | Performance optimization and compatibility testing | In progress (wider hardware testing by the maintainer and testers) |
| 10 | Windows installer and release builds | **Built and tested locally**; the GitHub workflow has not run yet (no repository), and clipzero.app does not serve `update.json` yet |

## What works today

**`clipzero.exe`**, the tray app with its main window (`src/app.rs`, `src/ui.rs`, `ui/*.slint`):
- Single instance. A second launch tells the running one to open its window, then exits. A manual launch opens the window; autostart (`--background`) does not.
- **Main window** (Slint, software renderer), styled after `docs/ui-concept.webp`. It is created when opened and dropped when closed, so a closed window costs no rendering and its memory is freed; ClipZero keeps running in the tray (a one-time notification says so). One event loop (Slint's) also dispatches the tray window's messages, so nothing else changed in the app's threading. Pages:
  - **Home**: recording pill with elapsed time, Pause, Screenshot and Clip buttons, totals (clips, size, length, quality) and the two newest rows of clips.
  - **Library**: all clips with thumbnails, title, age, size, length. Search (title or game), filter by game and age, sort by date/size/length. Clicking a card plays it in the app. Per-clip menu: play, open in default player, upload, show in folder, rename, move to Recycle Bin. The grid is a virtualized list of rows: only visible cards are built, and thumbnails load on demand into a 120-entry LRU cache.
  - **Games**: built-in and custom games with an on/off switch each (off = `excluded_games`); *Add game…* picks an `.exe` and names it from its version info.
  - **Settings**: recording (resolution, fps, clip length with its RAM estimate, bitrate, encoder from the installed hardware H.264 MFTs, capture mode, desktop mode), audio (tracks on/off, output and microphone device, a volume for each), game detection, Clip and Screenshot hotkeys (press-to-record, with the global hotkey suspended while recording it), startup, notifications, clips folder, About (incl. `AboutSlint`, required by Slint's royalty-free license).
  - **Player** (opened from a clip): video, timeline (click or drag to seek), play/pause, ±5 s, per-track audio switches (game/mic), trim marks (buttons or I/O keys) and *Save trimmed copy*, a details card (resolution, fps, length, size, tracks, location) with upload, open externally, show in folder, Recycle Bin. Keys: Space, ←/→, I, O, Esc.
  - **Storage**: clips total, drive free space, space per game; storage providers (add/edit/test/remove S3-compatible or Google Drive), the upload queue (progress, cancel, retry, copy link, clear finished) and upload settings (auto-upload, delete after upload, upload on metered connections).
  - **Home** also has Pause/Resume recording.
- **Clip library** (`src/library.rs`): a worker thread that indexes the clips folder (and its game subfolders) into SQLite (`%APPDATA%\ClipZero\library.db`). Only new or changed files (by size and mtime) have their MP4 header read; vanished files are dropped. It also renames clips and moves them to the Recycle Bin (`SHFileOperationW` + `FOF_ALLOWUNDO`). The folder is rescanned when the window opens, after each save, rename or delete, and when the clips folder changes.
- **Thumbnails**: Windows' own thumbnails (`IShellItemImageFactory`, i.e. Explorer's thumbnail cache), fetched on a background thread.
- **Game detection** (`src/games.rs`): a `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` hook resolves the foreground window's executable and matches it against the user's `custom_games` and `src/games.json`, then Windows' game list (`HKCU\System\GameConfigStore\Children`, Game Bar's undocumented store, filled from Microsoft's catalogue) and launcher install folders (`steamapps\common`, `Epic Games`, `EA Games`, `XboxGames`, …), minus `excluded_games` and launcher tools (`NOT_GAME_*` lists: Wallpaper Engine, SteamVR, Unreal Editor, crash handlers, launchers). Detected games are named from Steam's appmanifest or Epic's manifest, else the install folder, and keep the name they were first recorded under (`game_paths`). Optional window-title match covers generic executables such as `javaw.exe` for Minecraft. Tool windows and windows smaller than 320×240 are ignored.
- **Game exit**: a thread-pool wait (`RegisterWaitForSingleObject`) on the game's process handle stops the session and frees the buffer. No polling.
- **Recording session** (`src/session.rs`) per game. It captures the game window (or its monitor, if `capture: "monitor"`) at the monitor's resolution, optionally scaled to `height`. The window is letterboxed and resizes are followed. If the captured window closes and the same game has a new window in front (launcher or splash → game), recording follows it. After a video-pipeline failure, it restarts up to twice, then shows a notification.
- **Desktop mode** (`desktop_mode`, off by default; Settings › Recording & Audio, a switch on Home, and *Record entire desktop* in the tray menu). ClipZero stops looking for games and always records the whole monitor in use, with every app's sound (*Game sounds only* and the Capture choice don't apply). It follows whichever moved to another monitor last: the focused window (a 250 ms timer, since no event says a window moved to another monitor, plus the foreground hook) or the cursor (once it has stayed on the new monitor for two checks, so sweeping across one doesn't count). Hidden and minimized windows and the desktop itself (`Progman`/`WorkerW`, which span every monitor) are ignored as focus. A monitor of the same size takes over the running session (`Session::retarget`: a new WGC capture into the same encoder and replay buffer, so a clip spans the switch); one of another size starts a new session at its native resolution, so the buffer starts over. Clips and screenshots go to `clips_dir\Desktop`. Recording settings apply at once in this mode (the session restarts), as does a display change that removes the recorded monitor or changes its size. Failures restart the session up to twice in a row (within a minute of starting) before a notification. Updates install only while paused. Automatic compression with *hold while gaming* waits only while a known game is in front.
- **Replay buffer** (`src/replay.rs`): a bounded ring of compressed packets. It always starts on a keyframe and holds between `replay_seconds` and `replay_seconds` + one GOP (1 s). If an encoder ignores the GOP setting, a keyframe is forced after 2 s without one, and the ring is hard-capped at 2× `replay_seconds`, so memory stays bounded either way.
- **Audio** (`src/audio.rs`): system audio (WASAPI loopback of an output device) and an optional microphone, each on its own AAC-LC track (48 kHz stereo, 192 kbps). Either follows the Windows default device or uses a chosen one. The stream stays continuous on the session clock: silence fills gaps, and drift beyond 40 ms is corrected against WASAPI's QPC timestamps. Each track has a volume (`system_volume`, `microphone_volume`: 0–200%, gain = percent²; a boost is soft-limited instead of clipped). It is applied to the PCM before the encoder and changes a running recording at once (`Session::set_volumes`); at 100% samples pass through untouched. A changed default device is re-opened at once, a lost one every 2 s. A gap longer than the replay can hold (the PC slept) is skipped instead of encoded as silence. An unplugged chosen device records silence until it is back.
- **Global hotkey** (`RegisterHotKey`, default F8, `src/hotkey.rs`) and the tray "Save clip" item mux the buffer to `clips_dir\<Game>\<Game> <date time>.mp4` on a background thread. The file is written as `.mp4.part` and renamed when complete, and Exit waits for pending saves, so a clip saved just before quitting is kept. A notification shows game, length and size; clicking it opens the clip in Explorer.
- **Tray**: left click opens the window. Menu: open, status, save clip, pause/resume, open clips folder, settings, launch on Windows startup (HKCU Run key, `src/autostart.rs`), exit. The tray icon is re-added if Explorer restarts (`TaskbarCreated`).
- **Settings** (`src/settings.rs`): `%APPDATA%\ClipZero\settings.json`, created with defaults on first run, written by the Settings and Games pages. Partial or old files are filled with defaults and values are clamped. A broken file is never overwritten: defaults are used and a notification explains the problem. A UTF-8 BOM is accepted.
- **Log**: `%APPDATA%\ClipZero\clipzero.log` (local, 1 MB rollover), with session start/stop, encoder choice, warnings, saves and a diagnostics line every 60 s (CPU, RAM, dropped frames, buffer seconds/MB). Panics are logged.

- **Player** (`src/player.rs`): Media Foundation source reader with its video processor (software decode, `MF_LOW_LATENCY`), RGB32 scaled to fit 1280×720 → Slint image. Every audio track is decoded to 48 kHz s16 stereo, mixed by enabled tracks and played through WASAPI shared mode; the audio position is the clock (wall clock once audio has run out or there is none). Seeks are coalesced and show the target frame even when paused. Play at the end restarts.
- **Lossless trim** (`src/trim.rs`): copies packets from the keyframe at or before the start mark to the end mark into a new MP4 (`<name> (trimmed).mp4`, never overwriting), through the same MP4 writer as clips. It refuses files it would mangle (B-frames, audio other than 48 kHz stereo AAC) instead of writing a broken copy.
- **Storage providers** (`src/cloud/`): S3-compatible storage (AWS S3, Cloudflare R2, Backblaze B2, MinIO…; SigV4, path-style except `*.amazonaws.com`) and Google Drive (OAuth with PKCE and a loopback redirect, scope `drive.file`, uploads into a "ClipZero" folder). HTTP is WinHTTP (system TLS, certificates and proxy), hashing is BCrypt, secrets are in Windows Credential Manager (`ClipZero/<provider id>`), never in `settings.json`.
- **Upload queue** (`src/cloud/uploads.rs`): one worker thread, jobs in SQLite (`%APPDATA%\ClipZero\uploads.db`) so they survive restarts. S3: one PUT up to 8 MiB, multipart above (8 MiB parts; aborted on failure or cancel). Drive: resumable upload in 8 MiB chunks, resumed after an error from the last byte Google confirmed. S3 requests are tried up to 3 times on network errors, 5xx and 429 (2 s, 4 s back-off); Drive, after a network error or 5xx, waits and asks Google where to resume (up to 3 times). Links: presigned S3 URL (7 days) or a configured public URL; Drive "anyone with the link" if enabled. Metered connections pause uploads unless allowed. *Delete after upload* moves the local file to the Recycle Bin once every enabled provider has it.

- **Installer** (`installer/clipzero.iss`, Inno Setup 6): per-user install into `%LOCALAPPDATA%\Programs\ClipZero` (no admin prompt), Start-menu shortcut with AppUserModelID `ClipZero.ClipZero` (notifications are then titled "ClipZero"), optional desktop shortcut and "start with Windows" (first install only), Apps & features entry. It closes a running ClipZero through the tray's Exit command, so a clip being saved is finished first. The uninstaller removes the Run value and asks before deleting `%APPDATA%\ClipZero`; clips are never deleted.
- **Updater** (`src/update.rs`): daily check of `https://clipzero.app/update.json` (20 s after start, then every 24 h; off-switch in Settings › About). The manifest is signed with ECDSA P-256 (BCrypt) over version + installer SHA-256; the public key is built in. When an update is available: one notification per version, a banner on Home and a button in Settings › About. Clicking it downloads the installer (following GitHub's redirects), checks the hash, runs it with `/SILENT` and exits; the installer restarts ClipZero. It is disabled while recording. Copies that were not installed open the release page instead.
- **Release builds** (`scripts/release.ps1`, `.github/workflows/release.yml`, `docs/RELEASING.md`): version info and icon embedded in the exe (`build.rs`); a `v*` tag builds the installer, portable zip, signed `update.json` and checksums, and publishes a GitHub release (pre-release for `-suffix` tags).
- At startup the "Launch on Windows startup" setting is read from the Run key, so the installer's choice (or a change made elsewhere) is respected.

**`clipzero-record.exe`** (`src/bin/clipzero-record.rs`): runs one full session on the primary monitor for N seconds, prints diagnostics every second and saves the buffer. Used by `scripts/bench.ps1`.

Not implemented yet (do not assume otherwise): frame-accurate trimming (cuts start at a keyframe), storage limits/auto-cleanup, a library view of cloud-only clips, HEVC/AV1, a software-encoder fallback, code signing.

## Verification

All on the machine below. Test content came from FFmpeg (flash + beep at the same instant every second). ffplay played it as a stand-in "game".

| Check | Result |
|-------|--------|
| Unit tests (`cargo test`) | 24 pass (4 more are `#[ignore]` integration tests, below). Added in M7–M8: trim (keyframe start, 3 tracks, header duration), player PCM alignment/fit, SigV4 against AWS's documented examples, SHA-256/HMAC/base64url vectors, Credential Manager round-trip, URL splitting. Earlier: NAL/AVCC conversion, multi-track MP4 round-trip, ring-buffer bounds (incl. empty buffer, audio before first frame, no further keyframes), audio drift correction branches, real AAC encoder frame count/timing, settings parsing (partial file, clamping, BOM, broken file untouched), hotkey parsing, game matching, library index (scan, skip broken/non-MP4 files, rename, forget deleted, folder change), clip titles/formatting, hotkey capture from key presses |
| Window, driven through UI Automation (no mouse/keyboard) | 20 checks pass: window opens on launch; game switch writes/removes the exclusion; fps dropdown and mic switch save `settings.json`; search narrows 6 → 1 and back; rename renames the file and the card; delete moves the file to the Recycle Bin and removes the card; closing destroys the window but not the app; tray Open reopens it; Exit quits |
| Library at scale | 300 clips: first scan shown in 0.6 s, cached index in 0.3 s; only the 6 visible cards are built; 20 MB private memory with the Library open |
| Replay length | 8 s buffer → 8.10 s clip; 10 s buffer → 10.8 s clip (always within [X, X+1 s]) |
| Audio tracks | system track carries the test tone (−3 dB mean); mic track has room noise (−50 dB, not digital silence); no dropouts (`silencedetect`) |
| A/V sync, monitor capture | mean −1 ms over 10 flash/beep pairs, spread ±32 ms (≈2 frames, includes ffplay's own jitter) |
| A/V sync, window capture incl. mid-clip window resize | mean +3 ms over 11 pairs, spread −15…+17 ms |
| App end-to-end (`scripts/smoke-app.ps1`) | detection → recording → F8 save → notification → second launch opens the window, which shows "Recording · Smoke Test" and the new clip → game exit stops recording and the window shows "Not recording" → clean shutdown via tray Exit. Passes again after M7–M9 (M9 run). It refuses to start while a known game is running, which ClipZero would record instead |
| Save then Exit in the same instant | 30.7 s clip written completely, no `.part` left, decodes clean |
| Volumes (`clipzero-record --volume`, 440 Hz tone played through the speakers) | amplitude in the clip ×0.25 at 50%, ×1.000 at 100%, ×4.0 at 200%, silent at 0% |
| Volume sliders in the window (UI Automation and posted mouse messages) | value set and dragged; `settings.json` written on release only, not while dragging; slider disabled with its track off |
| Window resize mid-recording | followed; output stays 1920×1200, window letterboxed |
| Autostart | toggling writes/removes the HKCU Run value and updates settings |
| Long run, bounded memory | app recording a looping 60 fps window for 3.5 min, 30 s buffer: private memory 253.9 MB at 1, 2 and 3 min (flat), buffer steady at 31.0 s / 74.6 MB, 0 of 10,801 frames dropped, CPU 0.8–1.0% |
| All clips | decode clean with `ffmpeg -f null` |
| Player (`plays_seeks_and_ends`, ignored test on real clips) | 2-track clip, video-only clip and the sync clip: play, seek near the end while playing, mute a track, pause 0.5 s, resume, stop at the end; frame size constant; total wall time matches (3.4–5 s for 1 s + 2 s + 0.5 s pause); player alone 5.6% CPU, 71 MB |
| Player in the window, via UI Automation | all checks pass: timeline advances while playing, Pause button shown, two tracks listed (Game audio + Microphone), pause stops the timeline, mic can be muted, trimmed copy saved next to the clip, Back leaves the player, library lists the trimmed copy |
| Pause/resume from the window | 3 checks pass: Pause on Home pauses (pill shows Paused), sidebar says how to resume, Resume returns to Not recording |
| Trimmed copies (unit test) | first sample is a keyframe, 66 of 66 expected frames, all 3 tracks, movie-header duration within 20 ms of the cut (after the muxer timescale fix, ADR-16); a range past the end is refused |
| Cloud end-to-end against a local mock (`against_mock_services`, mock with an independent SigV4 check) | S3 single and multipart upload, usage, presigned link, cancel → multipart aborted; Drive PKCE sign-in, folder creation, resume after a 503, sharing; queue auto-delete and copy link |
| Storage page via UI Automation, against the mock S3 | 13 checks pass: wrong secret shows S3's error with a hint, test connection, provider saved to `settings.json` without its secret, secret in Credential Manager, upload from the clip menu, space used shown, copied presigned link downloads the 75 MB clip, auto-upload switch saves, remove deletes the provider and its secret |
| Real services, fake credentials (`real_services_reject_fake_credentials`) | AWS answers `S3 error 403 InvalidAccessKeyId`, Google `invalid_client`: TLS, signing and error mapping work against the real endpoints |
| Encoder memory and surface reuse (`memory_by_stage`, ignored test) | 300 frames of a blank texture: at most 2 frames in flight, 4 surfaces used; asserts a surface is never reused while its frame is in the encoder |
| Frame order after the surface change (M9 smoke clip) | the flash in the test video starts every 60 frames (±1, ffplay's jitter) across the clip; the one split flash lines up with the mid-recording window resize; decodes clean |
| Compress & Share (`compresses_a_real_clip`, ignored test; set `CLIPZERO_SHARE_CLIP` to a clip) | 30 s 1080p60 two-track clip: 9.5 MB Fast and Balanced → 960×540 60 fps, 4 MB Quality → 640×360 30 fps, 2 MB with no audio, a 5–12.5 s part → 7.5 s; every result under its target with at most one AAC track; a repeat is served from the cache; cancel leaves nothing. 1440p60, 720p30, 90 s and silent clips also meet their targets in one pass of 1–5 s on the GPU. A 90 s noise clip at 2 MB is refused with "try a bigger size" |
| Compress & Share in the window | card share button and the editor's Share (5.9–15.1 s, microphone off) → progress → 18.1 MB, "Discord Ready", clipboard holds the file (`FileDropList`, drop effect copy) with one AAC track and 9.2 s; second share reused from the cache; cancel and Esc work. Pasting into Discord itself is not tested |
| Updater signatures (unit tests) | key generation, sign/verify round trip; a raised version, another key, a flipped bit and a missing signature are all refused; version ordering (0.10.0 > 0.9.3) |
| Install → update → uninstall (scripted, local update server) | 21 checks pass: silent install of 0.1.0 per user (exe version, Start-menu shortcut, uninstall entry, Run value from the startup task, app started and adopted the startup choice); the update check offers 0.1.1 on Home and records it as announced; clicking *Update to 0.1.1* exits ClipZero, the installer runs, 0.1.1 starts from the same path (log: "installing update 0.1.1", "ClipZero 0.1.1 started"), the Run value is kept, and nothing more is offered; uninstall closes ClipZero and removes files, shortcut, uninstall entry and Run value, and keeps settings |
| Desktop mode: switch between two 1920×1080 monitors (`retarget_keeps_recording`, ignored test) | 3.6 s session switched halfway: one encoder, no gap over 100 ms (the static screen is encoded at 10 fps by design), frames from monitor 1 before and monitor 2 after, decodes clean |
| Desktop mode in the app (isolated `APPDATA`, NVIDIA H.264 Encoder MFT, two 1920×1080 monitors) | starts recording at launch without a game; cursor to the other monitor and back → two seamless switches; focus changes followed; F8 → `Desktop\Desktop <time>.mp4`, 6.7 s spanning both switches, video + audio, decodes clean; F7 screenshot of the monitor in use; Pause/Resume; tray *Record entire desktop* off (game detection back) and on; clean exit. Home shows the Desktop switch and "Recording · Desktop" without the program picker; Settings shows the switch. Monitors of different sizes and display changes are not tested (no such setup) |
| Real game, under GPU load | Roblox recorded by window capture at 1920×1200 60 fps: 3,601 frames encoded, 0 dropped, 0.57% CPU, 274–286 MB private memory with a full 31 s / 74 MB buffer (window open) |

**Not verified (no way to trigger here):** recovery from audio device unplug or default-device switch, recovery from GPU device loss, the forced-keyframe path (Intel honours the GOP), NVIDIA/AMD encoders, games with anti-cheat or exclusive fullscreen, Windows 10, uploads to real S3/R2/B2 buckets with real keys, **Google Drive against Google** (needs an OAuth client and a Google sign-in; only the mock and the `invalid_client` answer are tested).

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

Player (M7), 1920×1200 60 fps clip shown at 1280×720: 5.6% CPU and 71 MB for
the player alone, about 93 MB for the whole app while playing. Before
`MF_LOW_LATENCY` the source reader queued frames and used ~250 MB. GPU decode
(D3D11 device manager) was measured too: 1.7% CPU but +150 MB and dropped
frames when copying textures back for Slint (ADR-15).

Recording memory (M9): starting with 4 NV12 surfaces instead of 8 saved 15 MB
(encoder setup +75 → +60 MB in `memory_by_stage`). The app recording the
smoke-test window, 10 s buffer (26 MB), window closed: 193 MB private, 0.44% CPU,
0 of 3,601 frames dropped.

Real game (M9): Roblox, window capture 1920×1200 60 fps, 31 s buffer: 3,601
frames encoded, 0 dropped, 0.57% CPU, 274–286 MB private (incl. the open
window and the 74 MB buffer). GPU engine usage was not sampled.

Still to benchmark: a GPU-heavy game with GPU engine usage, on NVIDIA and AMD, at 1440p/4K, 120+ fps.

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

**ADR-10: Games are found from Windows' game list and launcher folders, plus a small JSON list and user entries.**
No list we keep could cover every small game. Windows' Game Bar list is maintained
by Microsoft; launcher folders catch first launches and games Microsoft doesn't
know, and work the same way on Linux and macOS later (`steamapps/common`). The
JSON list keeps games outside launcher folders (Minecraft by window title, Roblox,
Battle.net titles). There is no hosted game database (no backend). Detection never
touches the game process beyond reading its executable path.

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

**ADR-14: Cloud on Windows APIs, not crates.** WinHTTP (HTTP/TLS/proxy),
BCrypt (SHA-256, HMAC, random), Credential Manager (`CredWriteW`) and
`Windows.Networking.Connectivity` (metered) instead of `reqwest`/`rustls`,
`sha2`/`hmac`, `keyring` and an AWS/Google SDK. Same features, no TLS stack or
async runtime in the binary, and the user's proxy and certificate store just
work. Cost: ~1,500 lines in `src/cloud/` including tests. Redirects are off
because Google's resumable upload answers `308` without a Location.

**ADR-15: Software decode in the player.** Slint's software renderer needs
CPU pixels anyway; GPU decode saved CPU but added ~150 MB and dropped frames
on readback. With `MF_LOW_LATENCY`, software decode of a 1080p60 clip is 5.6%
CPU for a window the user is looking at. Revisit with a GPU renderer.

**ADR-16: Movie timescale 90 kHz in the MP4 writer.** The `mp4` crate converts
sample durations to the movie timescale with integer division, which truncated
them (Media Foundation then reported clips too short). Using the video track's
90 kHz timescale for the movie header makes the conversion exact. The library
now reads the video track's duration, and its index was rebuilt
(`user_version` 1).

**ADR-17: Lossless trim only, starting at a keyframe.** A copy is instant and
loses nothing; the 1 s GOP (ADR-4) bounds the extra lead-in to under 1 s. A
frame-exact start would re-encode the first GOP; not done yet.

**ADR-18: S3 path-style addressing, virtual-hosted only for `*.amazonaws.com`.**
R2, B2 and MinIO accept path style for any bucket name; AWS requires
virtual-hosted for new buckets.

**ADR-19: Google Drive with the user's own OAuth client unless one is built in.**
A public OAuth client for `drive.file` needs Google verification, and its
secret can't be kept secret in an open-source binary anyway (Google's installed
app flow treats it as public; PKCE protects the exchange). Builds can embed one
with `CLIPZERO_GOOGLE_CLIENT_ID`/`_SECRET`; otherwise the Storage page asks for
a client ID and secret from the user's Google Cloud project.

**ADR-20: Inno Setup, per-user, for the installer.** One script and one `setup.exe`, with no
admin prompt, which suits an app that only writes to the user's profile. Silent mode makes it
usable as the update payload. WiX/MSI is heavier and aimed at managed deployment. MSIX sandboxing
complicates the global hotkey, autostart and capture. A portable zip covers no-installer users.

**ADR-21: Own updater: a signed manifest, installs only on request.** About 200 lines on the
existing WinHTTP and BCrypt code, instead of a framework such as Velopack. The installer is a few
MB, so delta updates aren't worth it. The signature, not the server, is what's trusted, so the
manifest can be served from the website, from GitHub, or redirected between them. The release key
signs version + hash so an old release can't be passed off as newer.

**ADR-22: Desktop mode follows the user by switching the capture inside one session.** A WGC
capture is cheap to replace, while the encoder and replay buffer are what a clip is made of, so a
switch between monitors of the same size swaps only the capture (`Session::retarget`; texture
generations are unique per process so the encoder rebuilds its input view). Monitors of another
size get a new session at native size rather than being letterboxed into one output size.
Following needs a 250 ms poll of the focused window's and the cursor's monitor: no WinEvent
reports a window crossing monitors (`EVENT_OBJECT_LOCATIONCHANGE` fires for every cursor move).

## Known issues and limitations

- **Notifications are titled "clipzero.exe" in portable or self-built copies**, because Windows names toasts after the app's Start-menu shortcut and AppUserModelID; only installed copies have both. The installed title has not been checked visually.
- **Releases are not code-signed**: SmartScreen warns on first run (docs/RELEASING.md).
- **The updater compares numbers only**: `0.2.0-beta.1` and `0.2.0-beta.2` count as the same version.
- **Losing the update signing key** means installed copies can't be updated automatically; users would need to install a release signed with a new key by hand once.
- **Not tested:** the installer's interactive wizard and uninstall prompt (only silent runs were scripted), and the GitHub workflow itself.
- **Exclusive-fullscreen games** that bypass DWM may capture as black in window mode. Workaround: `"capture": "monitor"`. Not seen yet, because no real game has been tested.
- **The global hotkey is swallowed system-wide**: the game no longer receives F8. This is inherent to `RegisterHotKey`; change `hotkey` if a game needs the key.
- **Desktop mode, monitors of different sizes:** moving to a monitor of another size restarts recording at that size, so a clip only reaches back to the last such switch (the user chose native size over letterboxing into one size). Not tested: no such setup here.
- **Desktop mode records ClipZero's own window** like any other app, including the player.
- **Settings take effect for the next recording** (in desktop mode: immediately) (resolution, fps, clip length, bitrate, encoder, capture, audio devices); a running game recording keeps its settings, except the two volumes, which apply at once. Hand edits to `settings.json` are read at startup.
- **The library sees outside changes when it rescans** (window opened, clip saved/renamed/deleted, folder changed), not live while the window stays open.
- **Thumbnails depend on Windows thumbnails.** With Explorer set to "always show icons, never thumbnails", or for files Windows cannot decode, cards show a dark placeholder. Windows picks the thumbnail frame.
- **Hotkey capture** accepts F1–F24, Insert/Delete/Home/End/PageUp/PageDown/Pause, and letters/digits only with Ctrl, Alt or Win. Shifted symbols and PrintScreen cannot be recorded (PrintScreen can still be set in `settings.json`).
- **Software rendering cost:** scrolling a large library repaints on the CPU; fine at 1080p/1440p in testing, not yet measured on 4K.
- **Trims start at a keyframe**, up to 1 s before the start mark. Files with B-frames or non-48 kHz-stereo audio (i.e. not made by ClipZero) are refused, not trimmed.
- **The player decodes in software** (ADR-15): about 5–6% CPU while a clip plays; 4K clips are scaled to 1280×720 for display.
- **Interrupted S3 multipart uploads** are aborted on failure or cancel, but if ClipZero is killed mid-upload the parts stay in the bucket until a lifecycle rule removes them. The job restarts from the beginning.
- **Presigned S3 links expire after 7 days** (the SigV4 maximum). Set a public URL for buckets served publicly (e.g. an R2 custom domain) to get permanent links.
- **Google Drive needs an OAuth client** (ADR-19) and is untested against Google itself.
- **The library shows local clips only.** A clip deleted locally after upload is not listed, even though it is in the cloud.
- **No software-encoder fallback:** without a hardware H.264 encoder (some VMs, the Basic Display Adapter), recording fails with a notification.
- **Capture and encoding use the default GPU** (the one with the primary display). On hybrid laptops that is usually the iGPU, which leaves the dGPU to the game; it is not selectable.
- **Windows 10:** the yellow capture border may appear (removing it, `SetIsBorderRequired`, needs a newer build; the call's failure is ignored), and WinHTTP falls back to TLS 1.2. Neither is tested on Windows 10 yet.
- **AAC encoder priming** shifts audio by about 20 ms; this is inside the measured sync spread.
- **NV12 input surfaces are reused round-robin**, starting with 4 and growing to at most 8 while fewer than 2 spare surfaces remain beyond the frames still in the encoder. A surface counts as free once its frame's packet came out (`shortcut:` in `encoder.rs`). Intel keeps at most 2 frames in flight and stays at 4. The fix if corruption ever appears: `IMFTrackedSample`.
- **About 140 MB private memory once recording**, before the ring (bitrate × (buffer + 1 s)). Measured per stage at 1920×1200 (`memory_by_stage`, iGPU memory counts as private): D3D11 device 26 MB, captured-frame texture 14 MB, video processor 24 MB, 4 NV12 surfaces ~16 MB, Intel encoder MFT 18 MB, plus the WGC frame pool and buffers that fill while encoding. Most of it is driver allocations that only a different pipeline could avoid (e.g. a compute-shader conversion instead of the video processor).
- **The video processor uses ~18% of the iGPU's video-processing engine** and 24 MB of memory for BGRA→NV12 conversion; a compute shader may be cheaper. Not tried yet.
- **Colour metadata:** Intel's MFT writes no BT.709 VUI (`color_space=unknown`). Players assume BT.709 for HD, which matches what we encode.
- **H.264 level limits:** monitors above 4096 px wide, e.g. 5120×1440, likely need `height` set or HEVC.
- **HEVC/AV1 MP4s:** the mp4 crate only writes `avc1`, so `mux.rs` writes a placeholder and swaps in an `hvc1`/`av01` entry built from the bitstream (`hvcC` assumes 8-bit 4:2:0, which is all ClipZero encodes). Checked with ffprobe/ffmpeg and Media Foundation for HEVC from the Intel MFT; AV1 only against an SVT-AV1 stream, because this test PC has no AV1 MFT. The codec is offered only when a hardware encoder and a decoder exist, since the player, thumbnails and sharing decode through Media Foundation.
- **Game sounds only** uses process loopback on the game's PID with its child processes. A game whose audio comes from a separate, unrelated process would record silence.
- **Screenshots** are taken only while a game is recorded (they read the capture texture back), at the captured window's size.
- **Usage statistics** (`telemetry.rs`, Aptabase) are sent only by builds made with `CLIPZERO_APTABASE_KEY`. Each event is sent at once on its own thread; a failed send is dropped, not retried. The payload format was checked against Aptabase's server source, not yet against a live Aptabase app.
- The built-in game executable names come from common knowledge and are **not individually verified**. Corrections are welcome.

## Next tasks

1. Try a compute-shader BGRA→NV12 conversion against the video processor (24 MB, ~18% of the video engine); GPU engine usage while recording a GPU-heavy game.
2. Software rendering on a 4K monitor (library scroll, player); there is none on the test machine.
3. Compatibility runs that need other hardware: NVIDIA and AMD encoders, Windows 10, 1440p/4K and 120+ fps, games with anti-cheat or exclusive fullscreen.
4. Google Drive against Google with a real OAuth client; S3/R2/B2 with real buckets.
5. Publish: create the GitHub repository, add the `CLIPZERO_UPDATE_KEY` secret, serve `update.json` from clipzero.app, push the first tag (docs/RELEASING.md).
6. Code signing before a public release (SignPath for open source, or Azure Trusted Signing).
