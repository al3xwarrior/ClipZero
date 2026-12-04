//! Update check and install. ClipZero downloads a small manifest from
//! [`MANIFEST_URL`]; it names the newest version, its installer's URL and SHA-256,
//! and an ECDSA P-256 signature over both, made with the release key. The public key
//! is built in, so a tampered manifest or installer is refused, even one served from
//! a compromised website. Nothing is sent but the request itself (no ID, no usage data).

use std::path::{Path, PathBuf};

use windows::{
    Win32::Security::Cryptography::{
        BCRYPT_ECCKEY_BLOB, BCRYPT_ECCPRIVATE_BLOB, BCRYPT_ECCPUBLIC_BLOB, BCRYPT_ECDSA_P256_ALG_HANDLE, BCRYPT_ECDSA_PRIVATE_P256_MAGIC,
        BCRYPT_ECDSA_PUBLIC_P256_MAGIC, BCRYPT_FLAGS, BCRYPT_KEY_HANDLE, BCryptDestroyKey, BCryptExportKey, BCryptFinalizeKeyPair,
        BCryptGenerateKeyPair, BCryptImportKeyPair, BCryptSignHash, BCryptVerifySignature,
    },
    core::{HSTRING, PCWSTR, w},
};

use crate::cloud::{Error, hex, http, sha256};

pub const MANIFEST_URL: &str = "https://github.com/al3xwarrior/ClipZero/releases/latest/download/update.json";
/// Must match `AppUserModelID` on the installer's Start-menu shortcut.
pub const APP_ID: &str = "ClipZero.ClipZero";
/// The release key's public half (X ‖ Y). The private half signs releases (`examples/sign_update.rs`).
const PUBLIC_KEY: &str = "eb0ee134b7d298f8963d17bb08865df0ec09215a3bea9da57d8321f77db8873da6bb9022d7cfe2037a8a3225c1389bd341931013810689227d21035890adb2a3";

#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub version: String,
    pub url: String,
    pub sha256: String,
    pub notes: String,
    /// Release page, for builds that were not installed by the installer.
    pub page: String,
}

/// True when this copy was installed by the installer (which can then update it).
pub fn installed() -> bool {
    std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("unins000.exe").exists())).unwrap_or(false)
}

/// Compares dotted versions numerically: "0.10.0" is newer than "0.9.3".
pub fn newer(candidate: &str, current: &str) -> bool {
    let parts = |v: &str| v.split(['.', '-', '+']).take(3).map(|p| p.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    parts(candidate) > parts(current)
}

/// What the signature covers.
pub fn signed_message(version: &str, sha256: &str) -> Vec<u8> {
    format!("clipzero-update\n{version}\n{}\n", sha256.to_ascii_lowercase()).into_bytes()
}

/// Parses a manifest and checks its signature against `public_key` (hex X ‖ Y).
pub fn parse(json: &str, public_key: &str) -> Result<Update, Error> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|e| format!("bad update manifest: {e}"))?;
    let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    let u = Update { version: s("version"), url: s("url"), sha256: s("sha256").to_ascii_lowercase(), notes: s("notes"), page: s("page") };
    if u.version.is_empty() || !secure_url(&u.url) || u.sha256.len() != 64 {
        return Err("incomplete update manifest".into());
    }
    let sig = unhex(&s("signature")).ok_or("update manifest has no valid signature")?;
    if !verify(&unhex(public_key).ok_or("bad public key")?, &sha256(&signed_message(&u.version, &u.sha256)), &sig) {
        return Err("update manifest signature is invalid".into());
    }
    Ok(u)
}

/// Fetches the manifest. `Ok(None)` when this is the newest version.
pub fn check() -> Result<Option<Update>, Error> {
    // CLIPZERO_UPDATE_URL points a test at a local server; the signature check still applies.
    let url = std::env::var("CLIPZERO_UPDATE_URL").unwrap_or_else(|_| MANIFEST_URL.into());
    let r = get(&url, &mut |_, _| true)?;
    if !r.ok() {
        return Err(format!("update check: server answered {}", r.status).into());
    }
    let u = parse(&r.text(), PUBLIC_KEY)?;
    Ok(newer(&u.version, env!("CARGO_PKG_VERSION")).then_some(u))
}

/// Downloads the installer into the temp folder and checks its hash. `progress(done, total)`
/// returning false cancels.
pub fn download(u: &Update, progress: &mut dyn FnMut(u64, u64) -> bool) -> Result<PathBuf, Error> {
    let r = get(&u.url, progress)?;
    if !r.ok() {
        return Err(format!("download failed: server answered {}", r.status).into());
    }
    if hex(&sha256(&r.body)) != u.sha256 {
        return Err("the downloaded installer does not match the signed manifest".into());
    }
    let path = std::env::temp_dir().join(format!("ClipZero-Setup-{}.exe", u.version.replace(['/', '\\', ':'], "_")));
    std::fs::write(&path, &r.body)?;
    Ok(path)
}

/// Starts the installer silently. It closes ClipZero, replaces it and starts it again.
pub fn install(installer: &Path) -> Result<(), Error> {
    use windows::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let r = unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(installer.as_os_str()), w!("/SILENT /SUPPRESSMSGBOXES /NORESTART"), PCWSTR::null(), SW_SHOWNORMAL)
    };
    if r.0 as usize <= 32 { Err(format!("could not start the installer (error {})", r.0 as usize).into()) } else { Ok(()) }
}

/// GET that follows redirects (GitHub release downloads redirect to its CDN).
fn get(url: &str, progress: &mut dyn FnMut(u64, u64) -> bool) -> Result<http::Response, Error> {
    let mut url = url.to_string();
    for _ in 0..5 {
        let r = http::request_download("GET", &url, &[], progress)?;
        match (r.status, r.header("Location")) {
            (301 | 302 | 303 | 307 | 308, Some(next)) if secure_url(next) => url = next.to_string(),
            _ => return Ok(r),
        }
    }
    Err("too many redirects".into())
}

/// HTTPS, or plain HTTP to this machine (local tests).
fn secure_url(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://127.0.0.1:")
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    s.len().is_multiple_of(2).then(|| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect::<Option<Vec<_>>>())?
}

fn key_blob(magic: u32, key: &[u8]) -> Vec<u8> {
    let header = BCRYPT_ECCKEY_BLOB { dwMagic: magic, cbKey: 32 };
    let mut blob = unsafe { std::slice::from_raw_parts(&header as *const _ as *const u8, size_of::<BCRYPT_ECCKEY_BLOB>()) }.to_vec();
    blob.extend_from_slice(key);
    blob
}

struct Key(BCRYPT_KEY_HANDLE);
impl Drop for Key {
    fn drop(&mut self) {
        let _ = unsafe { BCryptDestroyKey(self.0) };
    }
}

fn import(blob_type: PCWSTR, magic: u32, key: &[u8]) -> Option<Key> {
    let mut h = BCRYPT_KEY_HANDLE::default();
    unsafe { BCryptImportKeyPair(BCRYPT_ECDSA_P256_ALG_HANDLE, None, blob_type, &mut h, &key_blob(magic, key), 0) }.ok().ok()?;
    Some(Key(h))
}

/// ECDSA P-256 verification of `signature` (r ‖ s) over a SHA-256 `hash`.
pub fn verify(public_key: &[u8], hash: &[u8; 32], signature: &[u8]) -> bool {
    if public_key.len() != 64 || signature.len() != 64 {
        return false;
    }
    import(BCRYPT_ECCPUBLIC_BLOB, BCRYPT_ECDSA_PUBLIC_P256_MAGIC, public_key)
        .is_some_and(|k| unsafe { BCryptVerifySignature(k.0, None, hash, signature, BCRYPT_FLAGS(0)) }.is_ok())
}

/// Signs a SHA-256 `hash` with a private key (X ‖ Y ‖ d). For the release tooling.
pub fn sign(private_key: &[u8], hash: &[u8; 32]) -> Result<Vec<u8>, Error> {
    if private_key.len() != 96 {
        return Err("the private key must be 96 bytes (192 hex digits)".into());
    }
    let k = import(BCRYPT_ECCPRIVATE_BLOB, BCRYPT_ECDSA_PRIVATE_P256_MAGIC, private_key).ok_or("invalid private key")?;
    let mut sig = vec![0; 64];
    let mut len = 0;
    unsafe { BCryptSignHash(k.0, None, hash, Some(&mut sig), &mut len, BCRYPT_FLAGS(0)) }.ok().map_err(|e| e.message())?;
    sig.truncate(len as usize);
    Ok(sig)
}

/// A new key pair: (private X ‖ Y ‖ d, public X ‖ Y). For the release tooling.
pub fn generate_key() -> Result<(Vec<u8>, Vec<u8>), Error> {
    unsafe {
        let mut h = BCRYPT_KEY_HANDLE::default();
        BCryptGenerateKeyPair(BCRYPT_ECDSA_P256_ALG_HANDLE, &mut h, 256, 0).ok().map_err(|e| e.message())?;
        let k = Key(h);
        BCryptFinalizeKeyPair(k.0, 0).ok().map_err(|e| e.message())?;
        let mut blob = vec![0; size_of::<BCRYPT_ECCKEY_BLOB>() + 96];
        let mut len = 0;
        BCryptExportKey(k.0, None, BCRYPT_ECCPRIVATE_BLOB, Some(&mut blob), &mut len, 0).ok().map_err(|e| e.message())?;
        let private = blob[size_of::<BCRYPT_ECCKEY_BLOB>()..len as usize].to_vec();
        let public = private[..64].to_vec();
        Ok((private, public))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(newer("0.10.0", "0.9.3"));
        assert!(newer("1.0.0", "0.99.99"));
        assert!(!newer("0.9.0", "0.9.0"));
        assert!(!newer("0.8.9", "0.9.0"));
    }

    #[test]
    fn signs_and_verifies_manifests() {
        let (private, public) = generate_key().unwrap();
        let digest = "ab".repeat(32);
        let sig = sign(&private, &sha256(&signed_message("1.2.3", &digest))).unwrap();
        let manifest = |version: &str, sig: &str| {
            serde_json::json!({ "version": version, "url": "https://example.com/s.exe", "sha256": digest, "signature": sig, "notes": "n" }).to_string()
        };
        let u = parse(&manifest("1.2.3", &hex(&sig)), &hex(&public)).unwrap();
        assert_eq!((u.version.as_str(), u.notes.as_str()), ("1.2.3", "n"));
        // A raised version, another key or a flipped bit must all be refused.
        assert!(parse(&manifest("9.9.9", &hex(&sig)), &hex(&public)).is_err());
        assert!(parse(&manifest("1.2.3", &hex(&sig)), &hex(&generate_key().unwrap().1)).is_err());
        let mut bad = sig.clone();
        bad[10] ^= 1;
        assert!(parse(&manifest("1.2.3", &hex(&bad)), &hex(&public)).is_err());
        assert!(parse(&manifest("1.2.3", ""), &hex(&public)).is_err());
    }
}
