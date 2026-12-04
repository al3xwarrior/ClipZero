# Releasing ClipZero

For a step-by-step walkthrough (building, the installer and your first release), see [BUILDING.md](BUILDING.md). This page explains how the pipeline and the updater work.

A release is a Git tag. GitHub Actions builds it and publishes a GitHub release with:

| File | What it is |
|------|------------|
| `ClipZero-Setup-x.y.z.exe` | The installer (Inno Setup): per-user, no admin prompt, Start-menu shortcut, uninstaller |
| `ClipZero-x.y.z-portable.zip` | `clipzero.exe` alone, for people who don't want an installer |
| `update.json` | The signed manifest the built-in updater reads |
| `SHA256SUMS.txt` | Checksums of the above |

## One-time setup

1. **Push the code to GitHub** (the repository is `al3xwarrior/ClipZero`).
2. **Add the update signing key as a secret.** The key pair was generated with
   `cargo run --release --example sign_update -- keygen`. Its public half is built into
   `src/update.rs`, and its private half is in `%USERPROFILE%\ClipZero-update-signing-key.txt`.
   In GitHub, go to *Settings › Secrets and variables › Actions › New repository secret*,
   name it `CLIPZERO_UPDATE_KEY`, and paste the file's contents.
3. **Back up the private key** somewhere offline, such as a password manager, then delete the file.
   - If the key is **lost**, installed copies can no longer be updated automatically: a new key
     means users must download a new version by hand once.
   - If the key **leaks**, someone could sign a malicious update. Treat it like a password.
4. **Serve `update.json` from the website.** ClipZero asks `https://clipzero.app/update.json`.
   The simplest setup is a redirect on the site to
   `https://github.com/al3xwarrior/ClipZero/releases/latest/download/update.json`.
   - With a static site in Coolify, add the redirect in the site's configuration. With Caddy or nginx in
     front of it, use a 302 rule for `/update.json`.
   - You can instead copy `update.json` into the site's public files for each release. Then you decide
     exactly when users are offered it.
   - Until the URL answers, update checks fail quietly; they are logged, and nothing is shown to the user.
5. *(Optional)* Secrets `CLIPZERO_GOOGLE_CLIENT_ID` / `CLIPZERO_GOOGLE_CLIENT_SECRET` build a Google
   OAuth client into releases, so users can sign in to Google Drive without creating their own.

## Each release

1. Set `version` in `Cargo.toml`, e.g. `0.2.0`, and run `cargo build` so `Cargo.lock` follows.
2. *(Optional)* Write `release-notes/v0.2.0.md`. Its text is the GitHub release description and
   what the app shows under "What's new". Without it, GitHub generates notes from the commits.
3. Commit, then tag and push:
   ```powershell
   git tag v0.2.0
   git push origin v0.2.0
   ```
4. The **Release** workflow checks that the tag matches `Cargo.toml`, runs the tests, builds,
   signs the manifest and publishes the release. Installed copies see it within a day, or at once
   with *Check for updates*.

**Test builds for friends:** a tag with a suffix, such as `v0.2.0-beta.1`, becomes a *pre-release*.
GitHub's "latest" link skips pre-releases, so the updater doesn't offer them. Share the installer
link directly. The updater compares only the numbers, so give each test build its own number
(`0.2.0-beta.1` and `0.2.0-beta.2` count as the same version).

## Building a release locally

```powershell
winget install JRSoftware.InnoSetup
$env:CLIPZERO_UPDATE_KEY = Get-Content $env:USERPROFILE\ClipZero-update-signing-key.txt
.\scripts\release.ps1 -Repo al3xwarrior/ClipZero
```

Output goes to `dist\`. Without `CLIPZERO_UPDATE_KEY`, everything except `update.json` is built.

## How updating works

1. At startup (after 20 s) and every 24 h, unless turned off in *Settings › About*, ClipZero
   downloads `update.json`. The request carries no ID or usage data.
2. The manifest's ECDSA P-256 signature, over its version and the installer's SHA-256, is checked
   against the public key in `src/update.rs`. A manifest that was changed or signed with another
   key is refused.
3. If the version is newer, one notification is shown per version, and Home and Settings › About
   show **Update to x.y.z**. Nothing installs until the user clicks it, and the button is disabled
   while a game is being recorded.
4. ClipZero downloads the installer, checks its SHA-256 against the signed manifest, starts it
   with `/SILENT` and exits. The installer replaces the files and starts ClipZero again.
   Settings, clips and the startup choice are kept.
5. Copies that were not installed (the portable zip, or a build from source) open the release page
   instead.

For tests, `CLIPZERO_UPDATE_URL` points the updater at another manifest. Plain HTTP is accepted
only for `127.0.0.1`.

## Code signing (later)

Releases are not code-signed yet. Windows SmartScreen shows "Windows protected your PC" the
first time someone runs the installer, and they must click *More info › Run anyway*. Options:
[SignPath.io](https://signpath.io) (free for open-source projects),
Azure Trusted Signing (about $10/month), or an OV certificate. Signing would be one more step in
`release.yml`, after the build and before the manifest, because the manifest hashes the signed
installer.
