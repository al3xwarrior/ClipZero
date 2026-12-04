# Building ClipZero yourself

This guide covers three jobs, from the simplest to the most involved:

1. [Build and run the app](#1-build-and-run-the-app) from source.
2. [Build the installer](#2-build-the-installer) on your own PC.
3. [Publish a release](#3-publish-a-release) that installed copies pick up as an update.

All commands are PowerShell, run from the repository folder (the one with `Cargo.toml`).
[RELEASING.md](RELEASING.md) explains the release pipeline and the updater in more depth.

## What you need

| Tool | Needed for | Install |
|------|------------|---------|
| Windows 10 (1903+) or 11, 64-bit | everything | – |
| Rust (stable, 1.88 or newer; the project uses edition 2024) | building | `winget install Rustlang.Rustup`, then `rustup default stable` |
| Visual Studio Build Tools with **Desktop development with C++** (MSVC + Windows SDK) | building (Rust's linker and the resource compiler) | `winget install Microsoft.VisualStudio.2022.BuildTools`, then tick that workload in the Visual Studio Installer |
| Inno Setup 6 | the installer | `winget install JRSoftware.InnoSetup` |
| Git | releases | `winget install Git.Git` |
| FFmpeg *(optional)* | some manual tests in DEVELOPMENT.md | – |

To check the toolchain:

```powershell
rustc --version
```

```powershell
cargo --version
```

## 1. Build and run the app

**Development build** (fast to compile, slower to run, with debug info):

```powershell
cargo build
```

The result is `target\debug\clipzero.exe`.

**Release build** (what users get; optimized, takes about a minute):

```powershell
cargo build --release
```

The result is `target\release\clipzero.exe`. It is self-contained, so you can copy that one file anywhere and run it.

**Run it:**

```powershell
.\target\release\clipzero.exe
```

Notes:

- **Only one ClipZero runs at a time.** If one is already running (installed or built), a new launch only opens the running one's window. To run a new build, first quit the running one: right-click the tray icon, then **Exit**.
- **A release build can't be rebuilt while it's running.** Windows locks `target\release\clipzero.exe`, so `cargo build --release` fails with "Access is denied". Exit ClipZero first.
- Settings, the clip index and the log are in `%APPDATA%\ClipZero`. Every build and the installed app share that folder.
- **Testing without touching your real clips or settings:** start the build with another `APPDATA` folder. Put a `settings.json` there with `"clips_dir"` set to a test folder:
  ```powershell
  $env:APPDATA = "$env:TEMP\clipzero-test"; .\target\debug\clipzero.exe
  ```
- ClipZero records any known game that is in front. Close your games before testing, or turn off *Settings › Game Detection*.

**Run the tests:**

```powershell
cargo test
```

Four integration tests are skipped by default because they need real clips or hardware. [DEVELOPMENT.md](../DEVELOPMENT.md) explains how to run them.

## 2. Build the installer

`scripts\release.ps1` does everything in one go: it runs the tests, makes the release build, and puts these in `dist\`:

- `ClipZero-Setup-<version>.exe`, the installer
- `ClipZero-<version>-portable.zip`
- `SHA256SUMS.txt`
- `update.json`, only when the signing key is set (see below)

```powershell
.\scripts\release.ps1 -Repo al3xwarrior/ClipZero
```

- The version comes from `version = "..."` in `Cargo.toml`.
- `-Repo` only decides the download links written into `update.json`.
- Add `-SkipTests` to skip `cargo test` when you are iterating on the installer itself.
- The installer script is `installer\clipzero.iss`. It shows Inno Setup's errors if the build fails.

**Install it on your PC** by double-clicking `dist\ClipZero-Setup-<version>.exe`. It installs for your user only (no admin prompt) into `%LOCALAPPDATA%\Programs\ClipZero`. If ClipZero is running, the installer closes it first. Uninstall from *Settings › Apps*; your clips are never deleted.

> Windows SmartScreen will say "Windows protected your PC" because the installer isn't code-signed. Click *More info › Run anyway*. See "Code signing" in [RELEASING.md](RELEASING.md).

## 3. Publish a release

Installed copies check `https://clipzero.app/update.json` once a day. When it names a newer version, they offer **Update to x.y.z**. Clicking it downloads the installer, checks it against the signed manifest, and runs it. Publishing a release means putting a new installer and a signed `update.json` where that check finds them.

### One-time setup

Do these once, before the first release.

**1. Get the update signing key in order.** Every `update.json` is signed with a private key. Its public half is built into the app (`PUBLIC_KEY` in `src/update.rs`), and the app refuses manifests signed with any other key.

- The original private key was saved to `%USERPROFILE%\ClipZero-update-signing-key.txt`. That file isn't there anymore.
  - If you moved it into a password manager or a backup, use that copy.
  - If you can't find it, make a new pair now, while no installed copy depends on the old one:
    ```powershell
    cargo run --release --example sign_update -- keygen
    ```
    Then:
    1. Copy the printed **public key** into `PUBLIC_KEY` in `src/update.rs` and commit that change.
    2. Save the **private key** in a password manager. Never commit it: `.gitignore` already ignores files named `*signing-key*`, but don't rely on that.
- **Once users have installed a release, the key can never change.** If it is lost, those users have to download the next version by hand. If it leaks, someone could push a fake update to them.

**2. Add the GitHub secret.**

1. Open https://github.com/al3xwarrior/ClipZero/settings/secrets/actions.
2. Click *New repository secret*, name it `CLIPZERO_UPDATE_KEY`, and paste the private key (the hex text only).
3. *(Optional)* Add `CLIPZERO_GOOGLE_CLIENT_ID` and `CLIPZERO_GOOGLE_CLIENT_SECRET` to build a Google Drive sign-in into releases. Without them, users enter their own OAuth client on the Storage page.

**3. Make `https://clipzero.app/update.json` answer.** Pick one:

- **Redirect (no work per release):** configure the site to send `/update.json` with a 302 to
  `https://github.com/al3xwarrior/ClipZero/releases/latest/download/update.json`.
- **Copy per release (you choose when users are offered it):** upload each release's `update.json` to the site yourself.

Until that URL works, update checks fail quietly. They are logged in `clipzero.log`; users see nothing.

**4. Make sure GitHub Actions is allowed** to run in the repository (*Settings › Actions › General*). The workflow is `.github\workflows\release.yml`.

### Each release

1. **Bump the version** in `Cargo.toml`, for example `version = "0.2.0"`, then let `Cargo.lock` follow:
   ```powershell
   cargo build
   ```
2. **Write the release notes** *(optional, recommended)* in `release-notes\v0.2.0.md`. That text becomes the GitHub release description and the app's "What's new". Without the file, GitHub writes notes from the commit list.
3. **Check the build** locally:
   ```powershell
   cargo test
   ```
   ```powershell
   .\scripts\release.ps1 -Repo al3xwarrior/ClipZero -SkipTests
   ```
   Install `dist\ClipZero-Setup-0.2.0.exe` and try it.
4. **Commit, tag and push:**
   ```powershell
   git commit -am "Release 0.2.0"
   ```
   ```powershell
   git push origin master
   ```
   ```powershell
   git tag v0.2.0
   ```
   ```powershell
   git push origin v0.2.0
   ```
5. **Watch the Release workflow** at https://github.com/al3xwarrior/ClipZero/actions. It checks that the tag matches `Cargo.toml`, runs the tests, builds, signs `update.json` and publishes the GitHub release with all files.
6. **Check that the update is offered.** On a PC with the *previous* version installed, open *Settings › About › Check for updates*. It should show **Update to 0.2.0**.

**Rules to remember:**

- The tag must be `v` + exactly the `Cargo.toml` version, or the workflow stops.
- Never reuse or move a tag that was published. Bump the version instead.
- **Test builds for friends:** a tag with a suffix, such as `v0.2.0-beta.1`, becomes a GitHub *pre-release*. The updater ignores those, so send the installer link directly. The updater compares only the numbers, so give each test build its own number.

### Releasing without GitHub Actions

You can sign and publish from your own PC:

```powershell
$env:CLIPZERO_UPDATE_KEY = "<private key hex>"
.\scripts\release.ps1 -Repo al3xwarrior/ClipZero -Notes release-notes\v0.2.0.md
```

Then create the GitHub release for tag `v0.2.0` by hand and upload every file in `dist\`. The download URL inside `update.json` points at that release, so the tag and file names must match exactly.

Close the PowerShell window afterwards, so the key doesn't stay in the environment.

## Troubleshooting

| Problem | Fix |
|---------|-----|
| `linker 'link.exe' not found` | Install the Visual Studio Build Tools with the C++ workload (see "What you need"). |
| `Access is denied` when building | A ClipZero built from this folder is running. Exit it from the tray. |
| A new build "doesn't start" | Another ClipZero (maybe the installed one) is running, and the launch only opened its window. Exit it from the tray. |
| `Inno Setup 6 (ISCC.exe) not found.` | `winget install JRSoftware.InnoSetup` |
| No `update.json` in `dist\` | `CLIPZERO_UPDATE_KEY` is not set in this PowerShell window. |
| Workflow fails at "Check the tag matches" | The tag and the `Cargo.toml` version differ. Delete the unpublished tag (`git tag -d v0.2.0`, then `git push origin :refs/tags/v0.2.0`), fix the version, tag again. |
| Installed copies never see the update | Open `https://clipzero.app/update.json` in a browser; it must show the new version. Then look in `%APPDATA%\ClipZero\clipzero.log` for the update check's error. |
