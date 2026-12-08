//! Cloud storage: S3-compatible object storage ([`s3`]: Cloudflare R2, Backblaze B2,
//! Amazon S3, MinIO, …) and Google Drive ([`gdrive`]), plus the upload queue
//! ([`uploads`]). Everything is built on Windows: WinHTTP for HTTPS ([`http`]),
//! CNG for hashing, Credential Manager for secrets.

pub mod gdrive;
pub mod http;
pub mod s3;
pub mod uploads;

use windows::{
    Win32::{
        Foundation::FILETIME,
        Security::{
            Credentials::{CRED_FLAGS, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredEnumerateW, CredFree, CredReadW, CredWriteW},
            Cryptography::{BCRYPT_HMAC_SHA256_ALG_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom, BCryptHash},
        },
    },
    core::{HSTRING, PWSTR},
};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut out = [0; 32];
    let _ = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut out) };
    out
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut out = [0; 32];
    let _ = unsafe { BCryptHash(BCRYPT_HMAC_SHA256_ALG_HANDLE, Some(key), data, &mut out) };
    out
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0; N];
    let _ = unsafe { BCryptGenRandom(None, &mut out, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    out
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn base64url(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut s = String::new();
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..=c.len() {
            s.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    s
}

/// RFC 3986 percent-encoding; `/` is kept when `keep_slash` (S3 object paths).
pub fn encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            b'/' if keep_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                // Bytes, not &s[..]: a multi-byte character after '%' must not split a char (panic).
                match std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()).ok_or(()) {
                    Ok(v) => out.push(v),
                    Err(_) => out.extend_from_slice(&b[i..i + 3]),
                }
                i += 3;
                continue;
            }
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// UTC "YYYYMMDDTHHMMSSZ" for a Unix time.
pub fn amz_date(unix: i64) -> String {
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", secs / 3600, secs / 60 % 60, secs % 60)
}

pub fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Secrets (S3 secret keys, Google refresh tokens) live in Windows Credential Manager,
/// encrypted for the Windows user, never in settings.json.
pub mod secret {
    use super::*;

    fn target(id: &str) -> HSTRING {
        HSTRING::from(format!("ClipZero/{id}"))
    }

    pub fn set(id: &str, value: &str) -> Result<(), Error> {
        let mut blob = value.as_bytes().to_vec();
        let mut target: Vec<u16> = format!("ClipZero/{id}").encode_utf16().chain([0]).collect();
        let mut user: Vec<u16> = "ClipZero".encode_utf16().chain([0]).collect();
        let cred = CREDENTIALW {
            Flags: CRED_FLAGS(0),
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target.as_mut_ptr()),
            Comment: PWSTR::null(),
            LastWritten: FILETIME::default(),
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: PWSTR::null(),
            UserName: PWSTR(user.as_mut_ptr()),
        };
        unsafe { CredWriteW(&cred, 0) }.map_err(|e| format!("could not save the secret in Credential Manager: {e}").into())
    }

    pub fn get(id: &str) -> Option<String> {
        unsafe {
            let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
            CredReadW(&target(id), CRED_TYPE_GENERIC, None, &mut cred).ok()?;
            let c = &*cred;
            let value = String::from_utf8_lossy(std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize)).into_owned();
            CredFree(cred as _);
            Some(value)
        }
    }

    pub fn delete(id: &str) {
        let _ = unsafe { CredDeleteW(&target(id), CRED_TYPE_GENERIC, None) };
    }

    /// Deletes every ClipZero secret (the uninstaller runs `clipzero.exe --forget`). Returns how many.
    pub fn forget_all() -> usize {
        forget("")
    }

    /// Deletes the secrets whose id starts with `prefix`.
    pub(super) fn forget(prefix: &str) -> usize {
        let mut names = Vec::new();
        unsafe {
            let (mut count, mut list) = (0u32, std::ptr::null_mut());
            if CredEnumerateW(&target(&format!("{prefix}*")), None, &mut count, &mut list).is_err() {
                return 0;
            }
            for i in 0..count as usize {
                names.push((**list.add(i)).TargetName.to_string().unwrap_or_default());
            }
            CredFree(list as _);
        }
        names.iter().filter(|n| unsafe { CredDeleteW(&HSTRING::from(n.as_str()), CRED_TYPE_GENERIC, None) }.is_ok()).count()
    }
}

/// True when Windows reports the internet connection as metered (or capped).
pub fn metered() -> bool {
    use windows::Networking::Connectivity::{NetworkCostType, NetworkInformation};
    (|| -> windows::core::Result<bool> {
        let cost = NetworkInformation::GetInternetConnectionProfile()?.GetConnectionCost()?;
        Ok(cost.NetworkCostType()? != NetworkCostType::Unrestricted || cost.ApproachingDataLimit()? || cost.OverDataLimit()?)
    })()
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_and_encodings() {
        // RFC 4231 test case 2 and the SHA-256 of "abc".
        assert_eq!(hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
        assert_eq!(hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        // RFC 7636 appendix B (PKCE).
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(base64url(&sha256(verifier.as_bytes())), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert_eq!(base64url(b"ab"), "YWI");
        assert_eq!(encode("Clip 1/ä+&.mp4", true), "Clip%201/%C3%A4%2B%26.mp4");
        assert_eq!(decode("a%20b+c%2Fd"), "a b c/d");
        assert_eq!(decode("%aé%é"), "%aé%é", "malformed escapes stay as they are");
        assert_eq!(amz_date(1_369_353_600), "20130524T000000Z");
        assert_eq!(amz_date(951_782_400 + 86_399), "20000229T235959Z");
        assert_ne!(random_bytes::<16>(), random_bytes::<16>());
    }

    /// End to end against the local mock services (scratch `mock_cloud.py`):
    /// `CLIPZERO_MOCK=http://127.0.0.1:PORT cargo test --lib cloud::tests::against_mock -- --ignored`
    #[test]
    #[ignore]
    fn against_mock_services() {
        use std::{path::PathBuf, sync::atomic::AtomicBool, time::Duration};

        use crate::settings::{Provider, ProviderKind, Settings};
        let base = std::env::var("CLIPZERO_MOCK").expect("CLIPZERO_MOCK");
        let dir = std::env::temp_dir().join(format!("clipzero_cloud_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Game")).unwrap();
        let write = |name: &str, n: usize| -> (PathBuf, Vec<u8>) {
            let data: Vec<u8> = (0..n).map(|i| (i * 7 + i / 977) as u8).collect();
            let p = dir.join(name);
            std::fs::write(&p, &data).unwrap();
            (p, data)
        };
        let (small, small_data) = write("small.mp4", 1 << 20);
        let (big, big_data) = write("big.mp4", 20 << 20 | 12345);
        let state = || -> serde_json::Value { serde_json::from_slice(&http::request("GET", &format!("{base}/_state"), &[], &[], &mut |_| true).unwrap().body).unwrap() };

        // S3: connection test, single and multipart uploads, usage across list pages, presigned link.
        let s3 = s3::S3 { endpoint: base.clone(), region: "us-east-1".into(), bucket: "clips".into(), access_key: "TESTKEY".into(), secret: "TESTSECRET".into(), public_url: String::new() };
        s3.test("ClipZero/").unwrap();
        s3.upload(&small, "ClipZero/Game/small.mp4", &mut |_| true).unwrap();
        let mut seen = 0;
        s3.upload(&big, "ClipZero/Game/big clip.mp4", &mut |n| {
            seen = n;
            true
        })
        .unwrap();
        assert_eq!(seen, big_data.len() as u64);
        assert_eq!(s3.usage("ClipZero/").unwrap(), (small_data.len() + big_data.len()) as u64);
        let link = s3.link("ClipZero/Game/big clip.mp4").unwrap();
        assert!(http::request("GET", &link, &[], &[], &mut |_| true).unwrap().body == big_data, "presigned link returns the clip");
        let e = s3.upload(&big, "ClipZero/cancel.mp4", &mut |n| n < 10 << 20).unwrap_err();
        assert!(e.is::<http::Canceled>(), "{e}");
        let e = s3::S3 { secret: "wrong".into(), ..s3.clone() }.test("").unwrap_err().to_string();
        assert!(e.contains("SignatureDoesNotMatch") && e.contains("Check the secret key"), "{e}");
        let st = state();
        assert_eq!(st["objects"]["ClipZero/Game/big clip.mp4"], hex(&sha256(&big_data)));
        assert_eq!(st["objects"]["ClipZero/Game/small.mp4"], hex(&sha256(&small_data)));
        assert!(st["objects"].get("ClipZero/clipzero-connection-test.txt").is_none(), "test object deleted");
        assert_eq!(st["aborted"][0], "ClipZero/cancel.mp4");
        assert_eq!(st["open_uploads"], 0);

        // Google Drive: browser sign-in with PKCE, folder, resumable upload through a server error, sharing.
        let ep = gdrive::Endpoints { auth: format!("{base}/auth"), token: format!("{base}/token"), api: format!("{base}/drive/v3"), upload: format!("{base}/upload/drive/v3") };
        // Stands in for the browser: follows the sign-in redirect to ClipZero's loopback listener.
        let browser = |url: &str| {
            let url = url.to_string();
            std::thread::spawn(move || {
                let r = http::request("GET", &url, &[], &[], &mut |_| true).unwrap();
                http::request("GET", r.header("Location").unwrap(), &[], &[], &mut |_| true)
            });
        };
        let refresh = gdrive::authorize("test-client", "test-secret", &ep, &browser, &AtomicBool::new(false)).unwrap();
        let d = gdrive::Drive::new("test-client", "test-secret", &refresh, ep.clone());
        assert_eq!(d.account().unwrap().email, "tester@example.com");
        let folder = d.folder("ClipZero").unwrap();
        assert_eq!(d.folder("ClipZero").unwrap(), folder, "the folder is found, not created again");
        let (id, link) = d.upload(&big, &folder, "big.mp4", &mut |_| true).unwrap();
        assert!(link.ends_with(&id));
        d.share(&id).unwrap();
        let st = state();
        assert_eq!(st["files"][&id]["sha256"], hex(&sha256(&big_data)), "resumed upload is intact");
        assert_eq!(st["files"][&id]["parents"][0], folder);
        assert_eq!(st["perms"][0]["type"], "anyone");
        let e = gdrive::Drive::new("test-client", "test-secret", "revoked", ep.clone()).account().unwrap_err().to_string();
        assert!(e.contains("sign in again"), "{e}");
        let e = gdrive::authorize("other-client", "x", &ep, &browser, &AtomicBool::new(false)).unwrap_err().to_string();
        assert!(e.contains("invalid_client"), "{e}");

        // The upload queue: auto-delete after upload, link on request.
        let pid = format!("mock-{}", std::process::id());
        secret::set(&pid, "TESTSECRET").unwrap();
        let provider = Provider { id: pid.clone(), kind: ProviderKind::S3, enabled: true, folder: "ClipZero".into(), endpoint: base.clone(), region: "us-east-1".into(), bucket: "clips".into(), access_key_id: "TESTKEY".into(), ..Default::default() };
        let settings = Settings { clips_dir: dir.clone(), providers: vec![provider], delete_after_upload: true, upload_on_metered: true, ..Default::default() };
        let clip = dir.join("Game").join("Game 2026-12-03 12-00-00.mp4");
        std::fs::write(&clip, &small_data).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let q = uploads::Uploads::spawn(dir.join("uploads.db"), settings, move |u| {
            let _ = tx.send(u);
        });
        q.send(uploads::Command::Enqueue(clip.clone()));
        let (mut uploaded, mut recycled, mut job) = (false, false, None);
        let done = |job: &Option<(i64, uploads::State, String)>| job.as_ref().is_some_and(|j| j.1 == uploads::State::Done);
        while !(uploaded && recycled && done(&job)) {
            match rx.recv_timeout(Duration::from_secs(20)).expect("queue stalled") {
                uploads::Update::Uploaded { .. } => uploaded = true,
                uploads::Update::Recycled(p) => recycled = p == clip,
                uploads::Update::Jobs(j) => job = j.first().map(|j| (j.id, j.state, j.error.clone())).or(job),
                _ => {}
            }
        }
        assert!(!clip.exists(), "the local copy went to the Recycle Bin");
        assert_eq!(job.as_ref().map(|j| j.1), Some(uploads::State::Done), "{job:?}");
        q.send(uploads::Command::CopyLink(job.unwrap().0));
        loop {
            if let uploads::Update::Link(l) = rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                assert!(l.unwrap().contains("/clips/ClipZero/Game/Game%202026-12-03%2012-00-00.mp4?X-Amz-Algorithm"));
                break;
            }
        }
        assert_eq!(state()["objects"]["ClipZero/Game/Game 2026-12-03 12-00-00.mp4"], hex(&sha256(&small_data)));
        drop(q);
        secret::delete(&pid);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Real services with made-up credentials (no user data): proves TLS through WinHTTP and
    /// that their error answers are understood. `cargo test --lib cloud::tests::real -- --ignored`
    #[test]
    #[ignore]
    fn real_services_reject_fake_credentials() {
        let s3 = s3::S3 { endpoint: "https://s3.amazonaws.com".into(), region: "us-east-1".into(), bucket: "clipzero-test-nonexistent-bucket".into(), access_key: "AKIAIOSFODNN7EXAMPLE".into(), secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(), public_url: String::new() };
        let e = s3.test("").unwrap_err().to_string();
        println!("Amazon S3: {e}");
        assert!(e.contains("S3 error 403 InvalidAccessKeyId"), "{e}");
        let ep = gdrive::Endpoints::default();
        let e = gdrive::Drive::new("clipzero-fake.apps.googleusercontent.com", "fake", "fake", ep).account().unwrap_err().to_string();
        println!("Google: {e}");
        assert!(e.contains("Google error 401: invalid_client"), "{e}");
    }

    #[test]
    fn stores_secrets_in_credential_manager() {
        let id = format!("test-{}", std::process::id());
        secret::set(&id, "s3cr3t/äö").unwrap();
        assert_eq!(secret::get(&id).as_deref(), Some("s3cr3t/äö"));
        secret::delete(&id);
        assert_eq!(secret::get(&id), None);
        // Only this test's own secrets, never a real provider's.
        for n in ["a", "b/client"] {
            secret::set(&format!("{id}-{n}"), "x").unwrap();
        }
        assert_eq!(secret::forget(&format!("{id}-")), 2);
        assert_eq!(secret::get(&format!("{id}-a")), None);
    }
}
