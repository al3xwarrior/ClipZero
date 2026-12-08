<p align="center"><img src="assets/logo.png" width="120" alt="ClipZero logo"></p>

# ClipZero

A free, open-source, lightweight game clipping tool for Windows.
Record in the background, press a hotkey, keep the last few seconds of gameplay.

**No ads. No subscriptions. No watermarks. No accounts. No telemetry. No hosted backend.**
Your clips stay on your machine, or go to storage *you* own.

> **Status: early development (milestones 1–8 of 10 done; 9 and 10 in progress).** ClipZero runs in
> the system tray, detects games, keeps a replay buffer with game audio
> (and optionally your microphone) and saves clips on a hotkey. The main window
> has a clip library with a built-in player and lossless trimming, a game list,
> settings, and uploads to your own S3-compatible storage (AWS S3, Cloudflare R2,
> Backblaze B2…) or Google Drive. Google Drive is not yet tested against Google
> itself. See [DEVELOPMENT.md](DEVELOPMENT.md) for exactly what works.

## Install

Download `ClipZero-Setup-x.y.z.exe` from the
[latest release](https://github.com/al3xwarrior/ClipZero/releases/latest) and run it. It installs
for your user only (no admin prompt), adds ClipZero to the Start menu, and can start it with
Windows. Uninstall from *Settings › Apps*; your clips are kept. A portable `.zip` is there too.

The installer is not code-signed yet, so Windows may show "Windows protected your PC" the first
time: click *More info › Run anyway*.

**Updates:** once a day ClipZero checks `clipzero.app` for a new version. The request carries no
ID or usage data, and you can turn it off in *Settings › About*. When an update is available,
Home shows an **Update** button. Nothing installs until you click it, and never while a game is
being recorded. Updates are signed; ClipZero refuses any installer that doesn't match the
release key.

![UI concept](docs/ui-concept.webp)

## Using it

1. Start `clipzero.exe`. The ClipZero window opens and an icon appears in the
   system tray. Closing the window keeps ClipZero running in the tray (it then
   uses about 3–12 MB of memory); click the tray icon to open it again.
2. Launch a supported game. ClipZero notices when its window comes to the
   front and starts recording into a replay buffer (30 s by default).
3. Press **F8** (or *Quick Clip* in the window) to save the last 30 seconds.
   A notification confirms it. Clips go to `Videos\ClipZero\<Game>\`.
4. When the game exits, recording stops and the buffer is freed.

The window has five pages:

- **Home**: recording status, Quick Clip, totals and your most recent clips.
- **Library**: every clip with its thumbnail. Search, filter by game and date,
  sort, and use each clip's ⋮ menu to play it, open it in your default player,
  upload it, show it in its folder, rename it, or move it to the Recycle Bin.
  Clicking a clip plays it in ClipZero: seek, mute the game or mic track, and
  set start/end marks (or press I and O) to *Save trimmed copy*. Trimming copies
  the selection without re-encoding, starting at the keyframe at or before the
  start mark (at most 1 s earlier); the original is kept.
  *Compress & Share* (on each clip, in its ⋮ menu and in the player) makes a
  copy that fits an upload limit (Discord Free 19.5 MB, Nitro Basic 49.5 MB,
  Lightweight 9.5 MB or a custom size), using the trim marks and the audio
  tracks that are on, and copies the file so Ctrl+V pastes it into Discord.
  Copies live in `%LOCALAPPDATA%\ClipZero\Shared`; the clip itself is never changed.
- **Games**: ClipZero records any game Windows recognises (Game Bar's list) or
  that a launcher installed (Steam, Epic, EA, GOG, Ubisoft, Xbox, Riot, Rockstar,
  Amazon, itch), plus a short built-in list and yours. Launcher tools such as
  Wallpaper Engine are left out. Turn any game off, or *Add game…* to pick any `.exe`.
- **Settings**: resolution, frame rate, clip length, bitrate, encoder, video
  format (H.264, or HEVC/AV1 when the PC can encode and play them: same quality
  in about 40% smaller files), capture mode, audio tracks and devices, game
  sounds only (leaves voice chat and music out), the Quick Clip and Screenshot
  hotkeys, startup, notifications,
  clips folder, and Sharing (default size and mode, preparing new clips
  in the background, waiting while gaming, how long compressed copies are kept).
- **Storage**: space used by clips, per game, and free space on the drive;
  your storage providers, the upload queue and upload settings (see below).

Home also has Pause/Resume. Right-click the tray icon for: open, save clip, pause/resume, open clips folder,
settings, launch on Windows startup, and exit. With *Launch on Windows startup*
on, ClipZero starts in the tray without opening its window.

### Uploading to your own storage

ClipZero has no server of its own: clips go straight from your PC to storage
you control. Add a provider on the Storage page:

- **S3 / R2 / B2**: endpoint (e.g. `https://<account>.r2.cloudflarestorage.com`,
  `https://s3.us-west-004.backblazeb2.com` or `https://s3.eu-central-1.amazonaws.com`), region (optional, read from the endpoint), bucket,
  access key ID and secret, optional folder and public URL. *Test* checks the
  keys with a small write and delete. Links are presigned and expire after 7 days,
  unless you set a public URL (e.g. an R2 custom domain).
- **Google Drive**: needs an OAuth client (desktop app type) from your own
  Google Cloud project, unless your build has one built in. Sign in opens your
  browser; ClipZero only gets access to files it creates (`drive.file`) and
  uploads into a *ClipZero* folder. Optionally makes links viewable by anyone
  with the link.

Secrets and tokens are kept in Windows Credential Manager, never in
`settings.json`. Upload any clip from its menu or the player, or turn on
*Auto-upload new clips*. *Delete after upload* moves the local file to the
Recycle Bin once every enabled provider has it. Uploads wait on metered
connections unless you allow them, survive restarts, and resume where possible.

### Settings file

Everything on the Settings and Games pages is stored in
`%APPDATA%\ClipZero\settings.json`. You can also edit it by hand while
ClipZero is not running:

| Key | Default | Meaning |
|-----|---------|---------|
| `replay_seconds` | `30` | Length of saved clips (5–1800; shortened so the buffer stays under 4 GB at the chosen bitrate) |
| `fps` | `60` | Recording frame rate (10–240) |
| `bitrate_mbps` | `20` | Video bitrate (1–150) |
| `height` | `null` | Output height (240–4320), e.g. `1080`; `null` = monitor's native resolution |
| `encoder` | `"auto"` | Or part of the hardware encoder's name: `"NVIDIA"`, `"AMD"`, `"Quick Sync"` |
| `codec` | `"h264"` | `"hevc"` or `"av1"`: recorded at 60% of `bitrate_mbps`; falls back to H.264 if the GPU can't |
| `capture` | `"window"` | `"window"` records only the game window; `"monitor"` the whole screen |
| `system_audio` / `microphone` | `true` / `false` | Separate audio tracks in the clip |
| `system_audio_device` / `microphone_device` | `null` | Audio endpoint id; `null` follows the Windows default |
| `game_audio_only` | `false` | Game track records only the game's process tree (Windows 10 2004+; else everything) |
| `hotkey` | `"F8"` | e.g. `"Alt+F10"`, `"Ctrl+Shift+S"` |
| `screenshot_hotkey` | `"Ctrl+F8"` | Saves a PNG of the recorded game next to its clips |
| `clips_dir` | `Videos\ClipZero` | Where clips are saved |
| `launch_on_startup` | `false` | Start with Windows (also in the tray menu) |
| `notifications` | `true` | Errors are always shown |
| `detect_games` | `true` | Turn automatic recording off |
| `custom_games` | `[]` | Games to add, e.g. `[{"name": "My Game", "exe": "mygame.exe"}]` |
| `excluded_games` | `[]` | Executables never to record, e.g. `["javaw.exe"]` |
| `providers` | `[]` | Storage providers (edit them on the Storage page; secrets are not stored here) |
| `auto_upload` / `delete_after_upload` / `upload_on_metered` | `false` | Upload settings |
| `check_updates` | `true` | Daily update check (Settings › About) |

The built-in game list is [src/games.json](src/games.json); additions welcome.
Recording changes apply from the next game session; everything else applies immediately.

The clip library index (`%APPDATA%\ClipZero\library.db`, SQLite) is only a
cache: the clips folder is the source of truth (the upload queue is in
`uploads.db` next to it) and is rescanned whenever the
window opens. Thumbnails come from Windows' own thumbnail cache.

## How it records

```
Windows Graphics Capture ──GPU copy──▶ D3D11 video processor ──NV12──▶ hardware H.264/HEVC/AV1 encoder (MFT)
   (game window texture)                (color convert + scale)          NVENC / AMF / Quick Sync
                                                                                  │
WASAPI (system loopback, microphone) ──▶ AAC encoder ─────────────┐               │ compressed packets
                                                                  ▼               ▼
                                                     replay ring buffer (bounded) ──hotkey──▶ MP4 (no re-encode)
```

Frames stay on the GPU end to end; only the compressed bitstream reaches the CPU.
No DLL injection into game processes. Game detection reacts to foreground-window
changes and process-exit notifications; nothing polls.

## Requirements

- Windows 10 2004+ or Windows 11, 64-bit (so far only tested on Windows 11; on Windows 10 a yellow capture border may show)
- A GPU with a hardware H.264 encoder (NVIDIA GTX 600+, AMD GCN+, Intel 4th gen+ / Arc)

## Building from source

For the full walkthrough (building, the installer and publishing updates), see
[docs/BUILDING.md](docs/BUILDING.md).

1. **Visual Studio 2022 C++ build tools.** Either Visual Studio 2022 with the
   *Desktop development with C++* workload, or the standalone
   [Build Tools for Visual Studio](https://visualstudio.microsoft.com/visual-cpp-build-tools/)
   with the same workload (MSVC v143 + a Windows 10/11 SDK).
2. **Rust** (stable, MSVC toolchain):
   ```powershell
   winget install --id Rustlang.Rustup -e
   ```
   Open a new terminal afterwards so `cargo` is on `PATH`.
3. **Build and test:**
   ```powershell
   cargo build --release
   cargo test
   ```
   To build in a Google OAuth client, set `CLIPZERO_GOOGLE_CLIENT_ID` and
   `CLIPZERO_GOOGLE_CLIENT_SECRET` when building.
   This produces `target\release\clipzero.exe` (the tray app) and
   `target\release\clipzero-record.exe` (a command-line recorder for testing).

## Testing and benchmarking

These scripts need [FFmpeg](https://ffmpeg.org) (`ffplay`, `ffprobe`) on `PATH`
for test content and validation; ClipZero itself does not use FFmpeg.

```powershell
.\scripts\smoke-app.ps1                    # end-to-end: detection, hotkey save, resize, window status, game exit, single instance
.\scripts\bench.ps1 -Seconds 30 -Load      # CPU, memory, dropped frames, GPU engine usage, output validation
.\target\release\clipzero-record.exe --seconds 10 --mic --out clip.mp4
```

`smoke-app.ps1` temporarily replaces your settings file and restores it afterwards.
For meaningful benchmark numbers, run `bench.ps1` without `-Load` while a game is in the foreground.

## Logs

`%APPDATA%\ClipZero\clipzero.log` — local only, never uploaded. Includes a
diagnostics line (CPU, memory, dropped frames, buffer size) every minute while recording.

## Packaging and releases

`cargo build --release` produces self-contained executables (no runtime DLLs
beyond what ships with Windows). `scripts/release.ps1` builds the installer
(Inno Setup), the portable zip and the signed update manifest; pushing a
`v*` tag does the same on GitHub Actions and publishes the release. See
[docs/RELEASING.md](docs/RELEASING.md).

## Contributing

Issues and pull requests are welcome. Read [DEVELOPMENT.md](DEVELOPMENT.md)
first: it records the architecture decisions, known issues and next tasks.
Keep changes small, run `cargo test`, and benchmark anything that touches the
recording path.

## License

[MIT](LICENSE)

The user interface is built with [Slint](https://slint.dev), used under the
Slint Royalty-free Desktop License 2.0; its required *About Slint* notice is on
the Settings page. ClipZero's own code is MIT.
