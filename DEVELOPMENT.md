# ClipZero development log

Tracks completed work, architecture decisions, known issues and next tasks.
Update it in the same commit as the change it describes.

## Roadmap

| # | Milestone | Status |
|---|-----------|--------|
| 1 | Environment setup and project scaffolding | **Done** |
| 2 | Hardware-accelerated recording proof of concept | **Done** (video only, CLI) |
| 3 | Rolling replay buffer, audio, global hotkeys | Next |
| 4 | Automatic game detection (+ window capture) | Planned |
| 5 | System tray, background operation, autostart, notifications | Planned |
| 6 | Desktop UI (Slint) and clip library (SQLite, thumbnails) | Planned |
| 7 | Playback and trimming | Planned |
| 8 | Storage providers (local, S3-compatible/R2/B2, Google Drive) | Planned |
| 9 | Performance optimization and compatibility testing | Planned |
| 10 | Windows installer and release builds | Planned |

## What works today (milestone 2)

`clipzero record` (see README) captures the primary monitor, encodes H.264 on
the GPU's hardware encoder at a constant frame rate and writes an MP4.

- WGC monitor capture into a GPU texture (`src/capture.rs`)
- GPU BGRA→NV12 conversion + aspect-preserving scaling via the D3D11 video processor (`src/encoder.rs`)
- Hardware H.264 through a Media Foundation encoder MFT picked by adapter LUID; CBR, 1 s GOP, no B-frames, low-latency mode (`src/encoder.rs`)
- Constant-rate frame pacing; repeats the last frame when the screen is static; counts dropped frames (`src/main.rs`)
- Copy-only MP4 muxing from Annex-B packets, timestamps from real PTS (`src/mux.rs`, unit tested)
- Per-second diagnostics: CPU %, working set, private bytes, dropped frames, bitstream size (`src/diag.rs`)
- `scripts/bench.ps1`: adds per-process GPU engine utilisation and ffprobe validation

Not implemented yet (do not assume otherwise): audio, replay buffer, hotkeys,
game detection, window capture, tray, UI, clip library, storage, settings.

## Benchmarks

Machine: Intel Core Ultra 9 285H, Intel Arc 140T iGPU (driver 32.0.101.8132),
32 GB RAM, Windows 11. Encoder: *Intel Quick Sync Video H.264 Encoder MFT*.
Release build, 60 fps, 20 Mbps CBR, animated 60 fps test pattern on screen (`bench.ps1 -Load`).

| Run | Frames | Dropped | CPU avg / peak (whole machine) | GPU engines (avg) | Output |
|-----|--------|---------|------------------|-------------------|--------|
| 1920×1200 native, 30 s | 1800 | 0 | ~0.7% / 1.27% | — | valid H.264 High, 1800 frames, decodes clean |
| scaled to 1728×1080, 20 s | 1200 | 0 | ~0.6% / 1.19% | video encode* 15%, video processing 18%, 3D 8% | valid, 1200 frames, decodes clean |

\* Intel's encoder runs on the media engine Windows labels "Video Decode".

Memory: ~1.4 MB private before init, ~150 MB after D3D11 + capture + encoder
init (see known issues), then +~2.4 MB/s of bitstream, because the PoC keeps
the whole recording in RAM. The replay buffer will bound this.

Still to benchmark: with a GPU-heavy game running, on NVIDIA and AMD, at 1440p/4K, 120+ fps.

## Architecture decisions

**ADR-1: Talk to Windows APIs directly through the `windows` crate (0.101) instead of using `windows-capture`.**
`windows-capture` 2.0.1 was evaluated. It creates its D3D11 device without
`D3D11_CREATE_DEVICE_VIDEO_SUPPORT`, which the video processor and Media
Foundation GPU encoding need. Its encoder (WinRT `MediaTranscoder`) also writes
finished files only, but a replay buffer needs individual compressed packets.
WGC setup is about 100 lines, so owning it costs little and gives us the device.

**ADR-2: Hardware encoding through Media Foundation encoder MFTs, not vendor SDKs or FFmpeg.**
NVIDIA, AMD and Intel each ship an H.264/HEVC hardware MFT with Windows
drivers, so one code path with no extra DLLs covers NVENC, AMF and Quick Sync.
Frames go in as D3D11 surfaces, so nothing is copied to the CPU.
Vendor SDKs (NVENC/AMF/oneVPL) would mean three integrations to maintain.
FFmpeg would add tens of MB of DLLs and licensing questions, and the build on
this machine (7.1) has no WGC source.
Revisit if an MFT proves limiting, e.g. lacking HEVC/AV1 options or quality controls.

**ADR-3: Constant frame rate driven by the encoder thread.**
WGC only delivers frames when the screen changes. The encoder samples the
latest captured texture on a fixed clock, so files are CFR and A/V sync is
simple. Timestamps come from the tick index; a late tick is counted as dropped,
and the next frame's timestamp jumps, so wall-clock sync is kept.

**ADR-4: No B-frames, 1 s GOP.**
With no B-frames, PTS = DTS, which keeps muxing, the replay ring and
trimming copy-only. A 1 s GOP means a saved clip or trim cut starts at most 1 s
early, with no re-encode.

**ADR-5: `mp4` crate (MIT) for muxing, not `muxide`.**
`muxide` supports only one audio track. The spec needs game audio and
microphone on separate tracks, and `mp4` supports any number. `mp4` can also
read files, for clip metadata later. We convert Annex-B to AVCC ourselves (~20 lines).

**ADR-6: One crate, one module per subsystem.**
Modules are `capture`, `encoder`, `mux` and `diag`, with `audio`, `replay`,
`hotkey`, `tray`, `ui`, `library` and `storage` to come. Split into a
workspace only if build times or reuse demand it.

**Planned stack, to be evaluated when its milestone starts:**
- UI: Slint
- Tray and hotkeys: `tray-icon` + `global-hotkey`
- Clip index: `rusqlite` (bundled SQLite)
- Audio: WASAPI loopback + microphone via the `windows` crate or the `wasapi` crate, AAC via the Media Foundation encoder
- Credentials: `keyring` (Windows Credential Manager)
- Storage: `aws-sdk-s3` or a lighter S3 signer for R2/B2/S3, Google Drive REST

## Known issues and limitations

- **Primary monitor only, fixed size.** If the monitor resolution changes mid-recording, the capture is not recreated. Window/game capture with resize handling arrives with milestone 4.
- **NV12 input slots are reused round-robin (8 slots)** on the assumption that the encoder holds fewer than 8 inputs. Low-latency mode should guarantee this, but it is not enforced. The fix if corruption ever shows up: `IMFTrackedSample`. Marked `shortcut:` in `encoder.rs`.
- **~150 MB private memory after init.** Most of it is the D3D11/Media Foundation/Intel MFT runtime and GPU allocations (an iGPU uses system RAM). Our own textures are ~55 MB at 1920×1200: 8 NV12 slots, the latest frame and 2 WGC pool buffers. To investigate in milestone 9: fewer slots, measuring a dGPU.
- **Video processing costs ~18% of the iGPU's video-processing engine** for the BGRA→NV12 conversion. A compute-shader conversion may be cheaper; benchmark in milestone 9.
- **Colour metadata:** Intel's MFT does not write BT.709 colour info into the SPS, so ffprobe reports `color_space=unknown`. Players assume BT.709 for HD, which matches what we encode, so this is cosmetic.
- Only tested on Intel Arc (Quick Sync). NVENC and AMF use the same code path but are **untested**.
- The PoC keeps the whole recording in RAM; the milestone 3 ring buffer replaces this.

## Next tasks (milestone 3)

1. Replay ring buffer: bounded `VecDeque<Packet>` evicting whole GOPs past the configured duration; snapshot + mux on save on a background thread.
2. Audio: WASAPI loopback (game/system) and microphone capture, AAC encode, separate MP4 tracks, PTS on the same clock as video.
3. Global hotkey (`global-hotkey`) that saves the last N seconds.
4. Recording health: surface encoder/device errors; recover from device loss (`DXGI_ERROR_DEVICE_REMOVED`) and display changes.
