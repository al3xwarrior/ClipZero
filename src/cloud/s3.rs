//! S3-compatible object storage (Cloudflare R2, Backblaze B2, Amazon S3, MinIO, Wasabi, …)
//! with AWS Signature Version 4. Clips up to `PART` bytes go up in one request, larger ones
//! as a multipart upload (aborted on failure, so no orphaned parts are left behind).

use std::{fs::File, io::Read, path::Path, time::Duration};

use super::{Error, amz_date, encode, hex, hmac_sha256, http, sha256, unix_now};

/// Multipart part size (S3's minimum is 5 MiB). Also the most memory an upload holds.
const PART: usize = 8 << 20;
const TRIES: u32 = 3;
/// Longest validity of a presigned link (SigV4 allows 7 days).
pub const LINK_SECONDS: u32 = 7 * 24 * 3600;

#[derive(Clone, Debug, Default)]
pub struct S3 {
    /// `https://host[:port]`, e.g. `https://<account>.r2.cloudflarestorage.com`.
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub access_key: String,
    pub secret: String,
    /// Public base URL for links (R2 public bucket, CDN); empty = presigned links.
    pub public_url: String,
}

/// The region an endpoint implies when none is given.
pub fn default_region(endpoint: &str) -> String {
    let host = http::split_url(endpoint).map_or("", |(_, h, _, _)| h);
    let parts: Vec<&str> = host.split('.').collect();
    if host.ends_with(".backblazeb2.com") || host.ends_with(".amazonaws.com") {
        // s3.<region>.backblazeb2.com, s3.<region>.amazonaws.com
        if let Some(i) = parts.iter().position(|p| *p == "s3" || p.starts_with("s3-"))
            && let Some(r) = parts.get(i + 1).filter(|r| **r != "amazonaws") {
                return r.to_string();
            }
        return "us-east-1".into();
    }
    if host.ends_with(".r2.cloudflarestorage.com") { "auto".into() } else { "us-east-1".into() }
}

/// A friendly name for the service behind an endpoint.
pub fn service_name(endpoint: &str) -> &'static str {
    let host = http::split_url(endpoint).map_or("", |(_, h, _, _)| h);
    if host.ends_with(".r2.cloudflarestorage.com") {
        "Cloudflare R2"
    } else if host.ends_with(".backblazeb2.com") {
        "Backblaze B2"
    } else if host.ends_with(".amazonaws.com") {
        "Amazon S3"
    } else {
        "S3-compatible storage"
    }
}

/// SigV4 signature over a request; `headers` must be lowercase and sorted, `query` sorted.
#[allow(clippy::too_many_arguments)] // the SigV4 inputs, as the spec lists them
fn signature(secret: &str, region: &str, date: &str, method: &str, path: &str, query: &[(String, String)], headers: &[(String, String)], payload: &str) -> String {
    let canonical_query: Vec<String> = query.iter().map(|(k, v)| format!("{}={}", encode(k, false), encode(v, false))).collect();
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{}\n", v.trim())).collect();
    let signed: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
    let request = format!("{method}\n{path}\n{}\n{canonical_headers}\n{}\n{payload}", canonical_query.join("&"), signed.join(";"));
    let day = &date[..8];
    let scope = format!("{day}/{region}/s3/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{date}\n{scope}\n{}", hex(&sha256(request.as_bytes())));
    let mut key = hmac_sha256(format!("AWS4{secret}").as_bytes(), day.as_bytes());
    for part in [region, "s3", "aws4_request"] {
        key = hmac_sha256(&key, part.as_bytes());
    }
    hex(&hmac_sha256(&key, to_sign.as_bytes()))
}

fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let start = xml.find(&format!("<{name}>"))? + name.len() + 2;
    let end = xml[start..].find(&format!("</{name}>"))? + start;
    Some(&xml[start..end])
}

fn xml_unescape(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&apos;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

impl S3 {
    fn region(&self) -> String {
        if self.region.trim().is_empty() { default_region(&self.endpoint) } else { self.region.trim().to_string() }
    }

    /// (Host header, base URL, canonical path) for an object key. Amazon S3 uses
    /// virtual-hosted buckets, everything else path-style buckets.
    fn locate(&self, key: &str) -> Result<(String, String, String), Error> {
        let (secure, host, port, _) = http::split_url(self.endpoint.trim_end_matches('/'))?;
        let scheme = if secure { "https" } else { "http" };
        let port = if port == if secure { 443 } else { 80 } { String::new() } else { format!(":{port}") };
        let key = encode(key, true);
        Ok(if host.ends_with(".amazonaws.com") {
            let host = format!("{}.{host}{port}", self.bucket);
            (host.clone(), format!("{scheme}://{host}"), format!("/{key}"))
        } else {
            let host = format!("{host}{port}");
            (host.clone(), format!("{scheme}://{host}"), format!("/{}/{key}", self.bucket))
        })
    }

    /// One signed request; non-2xx answers become errors with S3's code and message.
    fn send(&self, method: &str, key: &str, query: &[(&str, &str)], content_type: Option<&str>, body: &[u8], progress: &mut dyn FnMut(u64) -> bool) -> Result<http::Response, Error> {
        let (host, base, path) = self.locate(key)?;
        let date = amz_date(unix_now());
        let payload = hex(&sha256(body));
        let mut query: Vec<(String, String)> = query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        query.sort();
        let mut headers = vec![("host".to_string(), host), ("x-amz-content-sha256".into(), payload.clone()), ("x-amz-date".into(), date.clone())];
        if let Some(t) = content_type {
            headers.push(("content-type".into(), t.into()));
        }
        headers.sort();
        let sig = signature(&self.secret, &self.region(), &date, method, &path, &query, &headers, &payload);
        let signed: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
        let auth = format!("AWS4-HMAC-SHA256 Credential={}/{}/{}/s3/aws4_request, SignedHeaders={}, Signature={sig}", self.access_key, &date[..8], self.region(), signed.join(";"));
        let qs: Vec<String> = query.iter().map(|(k, v)| format!("{}={}", encode(k, false), encode(v, false))).collect();
        let url = if qs.is_empty() { format!("{base}{path}") } else { format!("{base}{path}?{}", qs.join("&")) };
        let mut send_headers: Vec<(&str, String)> = headers.iter().filter(|(k, _)| k != "host").map(|(k, v)| (k.as_str(), v.clone())).collect();
        send_headers.push(("authorization", auth));
        let r = http::request(method, &url, &send_headers, body, progress)?;
        let text = r.text();
        // CompleteMultipartUpload may fail with status 200 and an <Error> body.
        if !r.ok() || text.contains("<Error>") {
            let code = tag(&text, "Code").unwrap_or("");
            let msg = tag(&text, "Message").map(xml_unescape).unwrap_or_default();
            let hint = match (r.status, code) {
                (403, "InvalidAccessKeyId") => " Check the access key ID.",
                (403, "SignatureDoesNotMatch") => " Check the secret key and region.",
                (404, "NoSuchBucket") => " Check the bucket name.",
                (301, _) | (400, "AuthorizationHeaderMalformed") => " Check the region and endpoint.",
                _ => "",
            };
            return Err(format!("S3 error {} {code}: {msg}{hint}", r.status).trim().to_string().into());
        }
        Ok(r)
    }

    /// Retries network errors, 5xx and 429 answers.
    fn send_retry(&self, method: &str, key: &str, query: &[(&str, &str)], content_type: Option<&str>, body: &[u8], progress: &mut dyn FnMut(u64) -> bool) -> Result<http::Response, Error> {
        let mut attempt = 1;
        loop {
            match self.send(method, key, query, content_type, body, progress) {
                Err(e) if attempt < TRIES && retryable(&e) => {
                    std::thread::sleep(Duration::from_secs(2u64.pow(attempt)));
                    attempt += 1;
                }
                r => return r,
            }
        }
    }

    /// Uploads a file to `key`, reporting total bytes sent. Returning false from `progress` cancels.
    pub fn upload(&self, path: &Path, key: &str, progress: &mut dyn FnMut(u64) -> bool) -> Result<(), Error> {
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        let mut buf = Vec::with_capacity(PART.min(size as usize));
        if size as usize <= PART {
            file.read_to_end(&mut buf)?;
            self.send_retry("PUT", key, &[], Some("video/mp4"), &buf, progress)?;
            return Ok(());
        }
        let r = self.send_retry("POST", key, &[("uploads", "")], Some("video/mp4"), &[], &mut |_| true)?;
        let text = r.text();
        let id = tag(&text, "UploadId").ok_or("S3 did not return an upload ID")?.to_string();
        let parts = (|| -> Result<Vec<String>, Error> {
            let mut etags = Vec::new();
            let mut done = 0u64;
            loop {
                buf.clear();
                (&mut file).take(PART as u64).read_to_end(&mut buf)?;
                if buf.is_empty() {
                    return Ok(etags);
                }
                let n = (etags.len() + 1).to_string();
                let r = self.send_retry("PUT", key, &[("partNumber", &n), ("uploadId", &id)], None, &buf, &mut |sent| progress(done + sent))?;
                etags.push(r.header("ETag").ok_or("S3 did not return an ETag")?.to_string());
                done += buf.len() as u64;
            }
        })();
        let result = parts.and_then(|etags| {
            let body: String = etags.iter().enumerate().map(|(i, e)| format!("<Part><PartNumber>{}</PartNumber><ETag>{e}</ETag></Part>", i + 1)).collect();
            let body = format!("<CompleteMultipartUpload>{body}</CompleteMultipartUpload>");
            self.send_retry("POST", key, &[("uploadId", &id)], Some("application/xml"), body.as_bytes(), &mut |_| true).map(|_| ())
        });
        if result.is_err() {
            let _ = self.send("DELETE", key, &[("uploadId", &id)], None, &[], &mut |_| true);
        }
        result
    }

    /// Writes and deletes a small object, which proves the endpoint, bucket and keys work.
    pub fn test(&self, prefix: &str) -> Result<(), Error> {
        let key = format!("{prefix}clipzero-connection-test.txt");
        self.send("PUT", &key, &[], Some("text/plain"), b"ClipZero connection test", &mut |_| true)?;
        // Keys without delete permission still work for uploads.
        let _ = self.send("DELETE", &key, &[], None, &[], &mut |_| true);
        Ok(())
    }

    /// Bytes stored under `prefix`.
    pub fn usage(&self, prefix: &str) -> Result<u64, Error> {
        let (mut total, mut token) = (0u64, None::<String>);
        loop {
            let mut q = vec![("list-type", "2"), ("prefix", prefix)];
            if let Some(t) = &token {
                q.push(("continuation-token", t));
            }
            let r = self.send("GET", "", &q, None, &[], &mut |_| true)?;
            let text = r.text();
            total += text.split("<Size>").skip(1).filter_map(|s| s.split('<').next()?.parse::<u64>().ok()).sum::<u64>();
            match tag(&text, "NextContinuationToken") {
                Some(t) if tag(&text, "IsTruncated") == Some("true") => token = Some(xml_unescape(t)),
                _ => return Ok(total),
            }
        }
    }

    /// A link to the object: under `public_url` when set, otherwise presigned for 7 days.
    pub fn link(&self, key: &str) -> Result<String, Error> {
        if !self.public_url.trim().is_empty() {
            return Ok(format!("{}/{}", self.public_url.trim().trim_end_matches('/'), encode(key, true)));
        }
        self.presign(key, LINK_SECONDS, unix_now())
    }

    fn presign(&self, key: &str, expires: u32, now: i64) -> Result<String, Error> {
        let (host, base, path) = self.locate(key)?;
        let date = amz_date(now);
        let region = self.region();
        let mut query = vec![
            ("X-Amz-Algorithm".to_string(), "AWS4-HMAC-SHA256".to_string()),
            ("X-Amz-Credential".into(), format!("{}/{}/{region}/s3/aws4_request", self.access_key, &date[..8])),
            ("X-Amz-Date".into(), date.clone()),
            ("X-Amz-Expires".into(), expires.to_string()),
            ("X-Amz-SignedHeaders".into(), "host".into()),
        ];
        query.sort();
        let sig = signature(&self.secret, &region, &date, "GET", &path, &query, &[("host".into(), host)], "UNSIGNED-PAYLOAD");
        let qs: Vec<String> = query.iter().map(|(k, v)| format!("{}={}", encode(k, false), encode(v, false))).collect();
        Ok(format!("{base}{path}?{}&X-Amz-Signature={sig}", qs.join("&")))
    }
}

/// Network errors, 5xx and 429 are worth another try; other 4xx answers and cancels are not.
fn retryable(e: &Error) -> bool {
    let s = e.to_string();
    !e.is::<http::Canceled>() && (!s.starts_with("S3 error 4") || s.starts_with("S3 error 429"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";

    /// The "GET object" example from AWS's Signature Version 4 documentation.
    #[test]
    fn signs_like_the_aws_example() {
        let headers = [
            ("host", "examplebucket.s3.amazonaws.com"),
            ("range", "bytes=0-9"),
            ("x-amz-content-sha256", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            ("x-amz-date", "20130524T000000Z"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()));
        let sig = signature(SECRET, "us-east-1", "20130524T000000Z", "GET", "/test.txt", &[], &headers, &headers[2].1);
        assert_eq!(sig, "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41");
    }

    /// The presigned-URL example from the same documentation.
    #[test]
    fn presigns_like_the_aws_example() {
        let s3 = S3 { endpoint: "https://s3.amazonaws.com".into(), region: "us-east-1".into(), bucket: "examplebucket".into(), access_key: "AKIAIOSFODNN7EXAMPLE".into(), secret: SECRET.into(), public_url: String::new() };
        let url = s3.presign("test.txt", 86400, 1_369_353_600).unwrap();
        assert!(url.starts_with("https://examplebucket.s3.amazonaws.com/test.txt?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request"), "{url}");
        assert!(url.ends_with("&X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"), "{url}");
    }

    #[test]
    fn endpoints_regions_and_links() {
        assert_eq!(default_region("https://abc.r2.cloudflarestorage.com"), "auto");
        assert_eq!(default_region("https://s3.us-west-004.backblazeb2.com"), "us-west-004");
        assert_eq!(default_region("https://s3.eu-central-1.amazonaws.com"), "eu-central-1");
        assert_eq!(default_region("https://s3.amazonaws.com"), "us-east-1");
        assert_eq!(default_region("http://localhost:9000"), "us-east-1");
        assert_eq!(service_name("https://s3.us-west-004.backblazeb2.com"), "Backblaze B2");
        let s3 = S3 { endpoint: "http://127.0.0.1:9000/".into(), bucket: "clips".into(), public_url: "https://cdn.example.com/".into(), ..Default::default() };
        assert_eq!(s3.locate("ClipZero/A b.mp4").unwrap(), ("127.0.0.1:9000".into(), "http://127.0.0.1:9000".into(), "/clips/ClipZero/A%20b.mp4".into()));
        assert_eq!(s3.link("ClipZero/A b.mp4").unwrap(), "https://cdn.example.com/ClipZero/A%20b.mp4");
        assert_eq!(tag("<a><UploadId>x&amp;y</UploadId></a>", "UploadId"), Some("x&amp;y"));
    }
}
