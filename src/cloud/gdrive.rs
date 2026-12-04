//! Google Drive: OAuth 2.0 for installed apps (browser sign-in, loopback redirect, PKCE)
//! with the `drive.file` scope, so ClipZero only ever sees files it created. Clips go into
//! a "ClipZero" folder through resumable uploads that continue after network errors.
//!
//! Needs an OAuth client of type "Desktop app" from Google Cloud Console: built in at
//! compile time (`CLIPZERO_GOOGLE_CLIENT_ID`/`_SECRET`) or entered on the Storage page.

use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    net::TcpListener,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::{Error, base64url, decode, encode, http, random_bytes, sha256};

const SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
/// Chunk size; must be a multiple of 256 KiB. Also the most memory an upload holds.
const CHUNK: usize = 8 << 20;
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);

/// Client built into release builds, if the builder provided one.
pub const BUILT_IN_CLIENT: Option<(&str, &str)> = match (option_env!("CLIPZERO_GOOGLE_CLIENT_ID"), option_env!("CLIPZERO_GOOGLE_CLIENT_SECRET")) {
    (Some(id), Some(secret)) => Some((id, secret)),
    _ => None,
};

#[derive(Clone, Debug)]
pub struct Endpoints {
    pub auth: String,
    pub token: String,
    pub api: String,
    pub upload: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            auth: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token: "https://oauth2.googleapis.com/token".into(),
            api: "https://www.googleapis.com/drive/v3".into(),
            upload: "https://www.googleapis.com/upload/drive/v3".into(),
        }
    }
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{k}={}", encode(v, false))).collect::<Vec<_>>().join("&")
}

fn json_of(r: &http::Response) -> Result<Value, Error> {
    let v: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
    if r.ok() {
        return Ok(v);
    }
    // API errors: {"error": {"message"}}; OAuth errors: {"error": "invalid_client", "error_description"}.
    let msg = match (v["error"].as_str(), v["error_description"].as_str()) {
        (Some(code), Some(d)) => format!("{code}: {d}"),
        (Some(code), None) => code.to_string(),
        _ => v["error"]["message"].as_str().unwrap_or("").to_string(),
    };
    Err(format!("Google error {}: {msg}", r.status).into())
}

/// Signs in through the browser and returns a refresh token. `open` shows the sign-in page.
pub fn authorize(client_id: &str, client_secret: &str, ep: &Endpoints, open: &dyn Fn(&str), cancel: &AtomicBool) -> Result<String, Error> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let redirect = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let verifier = base64url(&random_bytes::<32>());
    let state = base64url(&random_bytes::<16>());
    let url = format!(
        "{}?{}",
        ep.auth,
        form(&[
            ("client_id", client_id),
            ("redirect_uri", &redirect),
            ("response_type", "code"),
            ("scope", SCOPE),
            ("code_challenge", &base64url(&sha256(verifier.as_bytes()))),
            ("code_challenge_method", "S256"),
            ("state", &state),
            ("access_type", "offline"),
            ("prompt", "consent"),
        ])
    );
    open(&url);

    let started = Instant::now();
    let code = loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(http::Canceled.into());
        }
        if started.elapsed() > SIGN_IN_TIMEOUT {
            return Err("sign-in timed out".into());
        }
        let Ok((mut stream, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut line = String::new();
        let _ = BufReader::new(&stream).read_line(&mut line);
        // "GET /?state=...&code=... HTTP/1.1"; anything else (favicon) gets a 404.
        let target = line.split_whitespace().nth(1).unwrap_or("");
        let params: Vec<(String, String)> = target
            .split_once('?')
            .map_or("", |(_, q)| q)
            .split('&')
            .filter_map(|p| p.split_once('='))
            .map(|(k, v)| (k.to_string(), decode(v)))
            .collect();
        let get = |k: &str| params.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let (status, page, result) = match (get("state"), get("code"), get("error")) {
            (Some(s), Some(c), _) if s == state => ("200 OK", "ClipZero is connected to Google Drive. You can close this tab.", Some(Ok(c))),
            (Some(s), _, Some(e)) if s == state => ("200 OK", "Sign-in was canceled. You can close this tab.", Some(Err(format!("Google sign-in failed: {e}")))),
            _ => ("404 Not Found", "Not found", None),
        };
        let html = format!("<!doctype html><meta charset=utf-8><title>ClipZero</title><body style=\"font:16px sans-serif;background:#101010;color:#eee;padding:40px\">{page}</body>");
        let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}", html.len());
        match result {
            Some(Ok(c)) => break c,
            Some(Err(e)) => return Err(e.into()),
            None => {}
        }
    };

    let body = form(&[
        ("code", &code),
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("redirect_uri", &redirect),
        ("grant_type", "authorization_code"),
        ("code_verifier", &verifier),
    ]);
    let r = http::request("POST", &ep.token, &[("content-type", "application/x-www-form-urlencoded".into())], body.as_bytes(), &mut |_| true)?;
    let v = json_of(&r)?;
    v["refresh_token"].as_str().map(str::to_string).ok_or_else(|| "Google returned no refresh token".into())
}

pub struct Drive {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    pub ep: Endpoints,
    access: Mutex<Option<(String, Instant)>>,
}

#[derive(Debug)]
pub struct Account {
    pub email: String,
    pub usage: u64,
}

impl Drive {
    pub fn new(client_id: &str, client_secret: &str, refresh_token: &str, ep: Endpoints) -> Self {
        Self { client_id: client_id.into(), client_secret: client_secret.into(), refresh_token: refresh_token.into(), ep, access: Mutex::new(None) }
    }

    /// A valid access token, refreshed a minute before it expires.
    fn token(&self) -> Result<String, Error> {
        let mut access = self.access.lock().unwrap();
        if let Some((t, until)) = access.as_ref().filter(|(_, until)| Instant::now() < *until) {
            let _ = until;
            return Ok(t.clone());
        }
        let body = form(&[("client_id", &self.client_id), ("client_secret", &self.client_secret), ("refresh_token", &self.refresh_token), ("grant_type", "refresh_token")]);
        let r = http::request("POST", &self.ep.token, &[("content-type", "application/x-www-form-urlencoded".into())], body.as_bytes(), &mut |_| true)?;
        if r.status == 400 && serde_json::from_slice::<Value>(&r.body).is_ok_and(|v| v["error"] == "invalid_grant") {
            return Err("Google Drive access was revoked or expired; sign in again".into());
        }
        let v = json_of(&r)?;
        let token = v["access_token"].as_str().ok_or("Google returned no access token")?.to_string();
        let secs = v["expires_in"].as_u64().unwrap_or(3600).saturating_sub(60);
        *access = Some((token.clone(), Instant::now() + Duration::from_secs(secs)));
        Ok(token)
    }

    fn call(&self, method: &str, url: &str, body: Option<&Value>) -> Result<Value, Error> {
        let mut headers = vec![("authorization", format!("Bearer {}", self.token()?))];
        let bytes = body.map(|b| b.to_string().into_bytes()).unwrap_or_default();
        if body.is_some() {
            headers.push(("content-type", "application/json; charset=UTF-8".into()));
        }
        json_of(&http::request(method, url, &headers, &bytes, &mut |_| true)?)
    }

    pub fn account(&self) -> Result<Account, Error> {
        let v = self.call("GET", &format!("{}/about?fields=user(emailAddress),storageQuota(usage)", self.ep.api), None)?;
        let usage = v["storageQuota"]["usage"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
        Ok(Account { email: v["user"]["emailAddress"].as_str().unwrap_or("").into(), usage })
    }

    /// The id of the "ClipZero" folder ClipZero created, creating it if needed.
    pub fn folder(&self, name: &str) -> Result<String, Error> {
        let q = format!("name = '{}' and mimeType = 'application/vnd.google-apps.folder' and trashed = false", name.replace('\'', "\\'"));
        let v = self.call("GET", &format!("{}/files?q={}&fields=files(id)&spaces=drive", self.ep.api, encode(&q, false)), None)?;
        if let Some(id) = v["files"][0]["id"].as_str() {
            return Ok(id.into());
        }
        let v = self.call("POST", &format!("{}/files?fields=id", self.ep.api), Some(&json!({"name": name, "mimeType": "application/vnd.google-apps.folder"})))?;
        v["id"].as_str().map(str::to_string).ok_or_else(|| "Google created no folder".into())
    }

    /// Uploads `path` into `folder` and returns (file id, link).
    pub fn upload(&self, path: &Path, folder: &str, name: &str, progress: &mut dyn FnMut(u64) -> bool) -> Result<(String, String), Error> {
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        let meta = json!({"name": name, "parents": [folder]}).to_string();
        let r = http::request(
            "POST",
            &format!("{}/files?uploadType=resumable&fields=id,webViewLink", self.ep.upload),
            &[
                ("authorization", format!("Bearer {}", self.token()?)),
                ("content-type", "application/json; charset=UTF-8".into()),
                ("x-upload-content-type", "video/mp4".into()),
                ("x-upload-content-length", size.to_string()),
            ],
            meta.as_bytes(),
            &mut |_| true,
        )?;
        if !r.ok() {
            json_of(&r)?;
        }
        let session = r.header("Location").ok_or("Google returned no upload session")?.to_string();

        let mut offset = 0u64;
        let mut failures = 0;
        let mut buf = Vec::with_capacity(CHUNK.min(size as usize));
        loop {
            buf.clear();
            file.seek(SeekFrom::Start(offset))?;
            (&mut file).take(CHUNK as u64).read_to_end(&mut buf)?;
            let range = if buf.is_empty() { format!("bytes */{size}") } else { format!("bytes {offset}-{}/{size}", offset + buf.len() as u64 - 1) };
            let headers = [("authorization", format!("Bearer {}", self.token()?)), ("content-range", range)];
            let sent = offset;
            match http::request("PUT", &session, &headers, &buf, &mut |n| progress(sent + n)) {
                Ok(r) if r.status == 200 || r.status == 201 => {
                    let v = json_of(&r)?;
                    let id = v["id"].as_str().ok_or("Google returned no file id")?.to_string();
                    return Ok((id, v["webViewLink"].as_str().unwrap_or("").to_string()));
                }
                // Incomplete: continue after the last byte Google has.
                Ok(r) if r.status == 308 => {
                    offset = r.header("Range").and_then(|v| v.rsplit('-').next()?.parse::<u64>().ok()).map_or(0, |end| end + 1);
                    failures = 0;
                }
                Ok(r) if r.status == 404 || r.status == 410 => return Err("the upload session expired".into()),
                Ok(r) if r.status < 500 => {
                    json_of(&r)?;
                    return Err(format!("Google answered {}", r.status).into());
                }
                Err(e) if e.is::<http::Canceled>() => return Err(e),
                // Network error or 5xx: ask Google where to resume (an empty PUT with "bytes */size").
                other => {
                    failures += 1;
                    if failures > 3 {
                        return Err(other.err().unwrap_or_else(|| "Google kept failing".into()));
                    }
                    std::thread::sleep(Duration::from_secs(2u64.pow(failures)));
                    let probe = [("authorization", format!("Bearer {}", self.token()?)), ("content-range", format!("bytes */{size}"))];
                    if let Ok(r) = http::request("PUT", &session, &probe, &[], &mut |_| true)
                        && r.status == 308 {
                            offset = r.header("Range").and_then(|v| v.rsplit('-').next()?.parse::<u64>().ok()).map_or(0, |end| end + 1);
                        }
                }
            }
        }
    }

    /// Lets anyone with the link view the file.
    pub fn share(&self, id: &str) -> Result<(), Error> {
        self.call("POST", &format!("{}/files/{id}/permissions?fields=id", self.ep.api), Some(&json!({"role": "reader", "type": "anyone"}))).map(|_| ())
    }
}
