<p align="center"><img src="assets/logo.png" width="120" alt="ClipZero logo"></p>

# ClipZero

A free, open-source, lightweight game clipping tool for Windows.
Record in the background, press a hotkey, keep the last few seconds of gameplay.

**No ads. No subscriptions. No watermarks. No accounts. No telemetry. No hosted backend.**
Your clips stay on your machine, or go to storage *you* own.

> **Status: early development (milestone 2 of 10).** What exists today is a
> command-line recording proof of concept: GPU capture + hardware encoding to MP4.
> There is no UI, replay buffer, audio, hotkey or tray icon yet. See
> [DEVELOPMENT.md](DEVELOPMENT.md) for exactly what works and what is planned.

![UI concept](docs/ui-concept.webp)

## How it records

```
Windows Graphics Capture ──GPU copy──▶ D3D11 video processor ──NV12──▶ hardware H.264 encoder (MFT)
   (BGRA texture)                       (color convert + scale)          NVENC / AMF / Quick Sync
                                                                                  │ compressed packets
                                                                                  ▼
                                                                           MP4 mux (no re-encode)
```

Frames stay on the GPU end to end; only the compressed bitstream reaches the CPU.
No DLL injection into game processes.

## Requirements

- Windows 10 2004+ or Windows 11, 64-bit (so far only tested on Windows 11)
- A GPU with a hardware H.264 encoder (NVIDIA GTX 600+, AMD GCN+, Intel 4th gen+ / Arc)

## Building from source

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

## Running the proof of concept

```powershell
.\target\release\clipzero.exe record --seconds 10 --fps 60 --out clip.mp4
```

Options: `--seconds N`, `--fps N` (1–240), `--bitrate-mbps N`, `--height N`
(scale, keeps aspect ratio), `--out FILE`. It records the primary monitor and
prints CPU, memory, dropped frames and bitstream size every second.

### Benchmarking

```powershell
.\scripts\bench.ps1 -Seconds 30 -Fps 60 -Load
```

This records while sampling the process's GPU engine usage and then validates
the file with `ffprobe` (needs [FFmpeg](https://ffmpeg.org) on `PATH`; ClipZero
itself does not use FFmpeg). `-Load` shows an animated test pattern; for
meaningful numbers, run it with a game in the foreground instead.

## Packaging

For now, `cargo build --release` produces a single self-contained
`target\release\clipzero.exe` (no runtime DLLs beyond what ships with Windows).
An installer is planned for milestone 10.

## Contributing

Issues and pull requests are welcome. Read [DEVELOPMENT.md](DEVELOPMENT.md)
first: it records the architecture decisions, known issues and next tasks.
Keep changes small, run `cargo test`, and benchmark anything that touches the
recording path.

## License

[MIT](LICENSE)
