//! Minimal synchronous HTTP(S) client on WinHTTP: Windows' own TLS (Schannel),
//! certificate store and proxy settings, and no extra crates in the binary.

use std::sync::OnceLock;

use windows::{
    Win32::Networking::WinHttp::*,
    core::{HSTRING, PCWSTR, w},
};

use super::Error;

pub struct Response {
    pub status: u16,
    headers: String,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

struct Handle(*mut core::ffi::c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn session() -> Result<*mut core::ffi::c_void, Error> {
    static SESSION: OnceLock<usize> = OnceLock::new();
    let h = *SESSION.get_or_init(|| unsafe {
        let agent = HSTRING::from(concat!("ClipZero/", env!("CARGO_PKG_VERSION")));
        let h = WinHttpOpen(&agent, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0);
        if !h.is_null() {
            // Resolve, connect, send, receive. Sends are per 64 KB write, so 60 s is generous.
            let _ = WinHttpSetTimeouts(h, 30_000, 30_000, 60_000, 60_000);
            let protocols = (WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3).to_le_bytes();
            if WinHttpSetOption(Some(h), WINHTTP_OPTION_SECURE_PROTOCOLS, Some(&protocols)).is_err() {
                // Windows 10 has no TLS 1.3 in WinHTTP and may reject the flag; then ask for TLS 1.2 alone.
                let _ = WinHttpSetOption(Some(h), WINHTTP_OPTION_SECURE_PROTOCOLS, Some(&WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2.to_le_bytes()));
            }
        }
        h as usize
    });
    if h == 0 { Err("WinHTTP is unavailable".into()) } else { Ok(h as _) }
}

/// Splits `http[s]://host[:port]/path?query` into (secure, host, port, path-and-query).
pub fn split_url(url: &str) -> Result<(bool, &str, u16, String), Error> {
    let (secure, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("not an http(s) URL: {url}").into());
    };
    let (authority, path) = match rest.find(['/', '?']) {
        Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], rest[i..].to_string()),
        Some(i) => (&rest[..i], format!("/{}", &rest[i..])), // "host?query"
        None => (rest, "/".to_string()),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') || h.ends_with(']') => (h, p.parse().map_err(|_| format!("bad port in {url}"))?),
        _ => (authority, if secure { 443 } else { 80 }),
    };
    if host.is_empty() {
        return Err(format!("no host in {url}").into());
    }
    Ok((secure, host, port, path))
}

/// Sends a request. `progress(sent)` is called while the body uploads; returning false cancels.
pub fn request(method: &str, url: &str, headers: &[(&str, String)], body: &[u8], progress: &mut dyn FnMut(u64) -> bool) -> Result<Response, Error> {
    send(method, url, headers, body, progress, &mut |_, _| true)
}

/// Sends a request without a body. `progress(received, total)` is called while the answer
/// downloads (`total` is 0 if the server did not say); returning false cancels.
pub fn request_download(method: &str, url: &str, headers: &[(&str, String)], progress: &mut dyn FnMut(u64, u64) -> bool) -> Result<Response, Error> {
    send(method, url, headers, &[], &mut |_| true, progress)
}

fn send(
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: &[u8],
    progress: &mut dyn FnMut(u64) -> bool,
    received: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<Response, Error> {
    let (secure, host, port, path) = split_url(url)?;
    unsafe {
        let connect = WinHttpConnect(session()?, &HSTRING::from(host), port, 0);
        if connect.is_null() {
            return Err(net_error(host));
        }
        let connect = Handle(connect);
        let flags = if secure { WINHTTP_FLAG_SECURE } else { WINHTTP_OPEN_REQUEST_FLAGS(0) };
        let req = WinHttpOpenRequest(connect.0, &HSTRING::from(method), &HSTRING::from(path.as_str()), PCWSTR::null(), PCWSTR::null(), std::ptr::null(), flags);
        if req.is_null() {
            return Err(net_error(host));
        }
        let req = Handle(req);
        // Answers are returned as they are: Google's resumable uploads answer "308 Resume
        // Incomplete" without a Location, which WinHTTP would otherwise treat as a failed redirect.
        let _ = WinHttpSetOption(Some(req.0), WINHTTP_OPTION_DISABLE_FEATURE, Some(&WINHTTP_DISABLE_REDIRECTS.to_le_bytes()));
        let mut all = String::new();
        for (k, v) in headers {
            all.push_str(&format!("{k}: {v}\r\n"));
        }
        if !all.is_empty() {
            let wide: Vec<u16> = all.encode_utf16().collect();
            WinHttpAddRequestHeaders(req.0, &wide, WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE).map_err(|e| e.to_string())?;
        }
        WinHttpSendRequest(req.0, None, None, 0, body.len() as u32, 0).map_err(|_| net_error(host))?;
        let mut sent = 0;
        for chunk in body.chunks(64 * 1024) {
            let mut n = 0;
            WinHttpWriteData(req.0, Some(chunk.as_ptr() as _), chunk.len() as u32, &mut n).map_err(|_| net_error(host))?;
            sent += n as u64;
            if !progress(sent) {
                return Err(Canceled.into());
            }
        }
        WinHttpReceiveResponse(req.0, std::ptr::null_mut()).map_err(|_| net_error(host))?;

        let mut status = 0u32;
        let mut len = 4u32;
        WinHttpQueryHeaders(req.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, PCWSTR::null(), Some(&mut status as *mut u32 as _), &mut len, std::ptr::null_mut())
            .map_err(|e| e.to_string())?;
        let mut len = 0u32;
        let _ = WinHttpQueryHeaders(req.0, WINHTTP_QUERY_RAW_HEADERS_CRLF, PCWSTR::null(), None, &mut len, std::ptr::null_mut());
        let mut raw = vec![0u16; len as usize / 2 + 1];
        let headers = match WinHttpQueryHeaders(req.0, WINHTTP_QUERY_RAW_HEADERS_CRLF, PCWSTR::null(), Some(raw.as_mut_ptr() as _), &mut len, std::ptr::null_mut()) {
            Ok(()) => String::from_utf16_lossy(&raw[..len as usize / 2]),
            Err(_) => String::new(),
        };

        let total = headers
            .lines()
            .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.trim().parse().ok()))
            .unwrap_or(0u64);
        let mut body = Vec::new();
        loop {
            let mut avail = 0;
            WinHttpQueryDataAvailable(req.0, &mut avail).map_err(|_| net_error(host))?;
            if avail == 0 {
                break;
            }
            let start = body.len();
            body.resize(start + avail as usize, 0);
            let mut n = 0;
            WinHttpReadData(req.0, body[start..].as_mut_ptr() as _, avail, &mut n).map_err(|_| net_error(host))?;
            body.truncate(start + n as usize);
            if !received(body.len() as u64, total) {
                return Err(Canceled.into());
            }
        }
        Ok(Response { status: status as u16, headers, body })
    }
}

/// The user canceled the transfer.
#[derive(Debug)]
pub struct Canceled;
impl std::fmt::Display for Canceled {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("canceled")
    }
}
impl std::error::Error for Canceled {}

fn net_error(host: &str) -> Error {
    let e = windows::core::Error::from_thread();
    let code = e.code().0 as u32 & 0xffff;
    let what = match code {
        12002 => "the connection timed out".to_string(),
        12007 => "the server name could not be resolved".to_string(),
        12029 | 12030 => "the connection failed".to_string(),
        12175 | 12045 | 12057 | 12038 | 12037 => "the server's TLS certificate was rejected".to_string(),
        _ => format!("network error {code}"),
    };
    format!("{host}: {what}").into()
}

/// Opens a URL in the default browser.
pub fn open_browser(url: &str) {
    use windows::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(url), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_urls() {
        assert_eq!(split_url("https://a.b.com/x/y?z=1").unwrap(), (true, "a.b.com", 443, "/x/y?z=1".into()));
        assert_eq!(split_url("http://127.0.0.1:9000").unwrap(), (false, "127.0.0.1", 9000, "/".into()));
        assert_eq!(split_url("http://127.0.0.1:5000?code=a/b").unwrap(), (false, "127.0.0.1", 5000, "/?code=a/b".into()));
        assert!(split_url("ftp://x").is_err());
        assert!(split_url("https://:80/").is_err());
    }
}
