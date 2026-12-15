//! Anonymous usage statistics, sent to Aptabase (aptabase.com). On by default; turned off with
//! Settings › About › "Share anonymous usage statistics", which also shows exactly what is sent.
//!
//! Sent: the app version, Windows build, the GPU's vendor and model, recording and sharing
//! settings, and one event each time a clip, screenshot, compressed copy or upload is made or a
//! recording fails (with at most an error code). Never sent: file or folder names, game names,
//! hotkeys, storage accounts, error messages, or any ID that outlives the session.
//! Aptabase derives a country from the request and does not store the IP address.
//!
//! The app key is baked in at build time (`CLIPZERO_APTABASE_KEY`); builds without one send nothing.

use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::settings::Settings;

const KEY: Option<&str> = option_env!("CLIPZERO_APTABASE_KEY");

static ENABLED: AtomicBool = AtomicBool::new(false);
/// The session id and when it was last used: a new one after an hour without events, as Aptabase's SDKs do.
static SESSION: Mutex<Option<(String, Instant)>> = Mutex::new(None);

/// Aptabase's events endpoint for an app key ("A-EU-…" or "A-US-…"); None for other keys.
fn endpoint(key: &str) -> Option<&'static str> {
    match key.split('-').nth(1)? {
        "EU" => Some("https://eu.aptabase.com/api/v0/events"),
        "US" => Some("https://us.aptabase.com/api/v0/events"),
        _ => None,
    }
}

/// Whether this build can send at all (it has an app key).
pub fn available() -> bool {
    KEY.is_some_and(|k| endpoint(k).is_some())
}

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Sends one event in the background, if statistics are on. `props` holds strings and numbers only.
pub fn track(name: &'static str, props: Value) {
    let (Some(key), true) = (KEY, ENABLED.load(Ordering::Relaxed)) else { return };
    let Some(url) = endpoint(key) else { return };
    let body = json!([event(name, props, &session())]).to_string();
    std::thread::spawn(move || {
        let headers = [("App-Key", key.to_string()), ("Content-Type", "application/json".to_string())];
        match crate::cloud::http::request("POST", url, &headers, body.as_bytes(), &mut |_| true) {
            Ok(r) if r.ok() => {}
            Ok(r) => crate::log::debug(format_args!("statistics: {} {}", r.status, r.text())),
            Err(e) => crate::log::debug(format_args!("statistics: {e}")),
        }
    });
}

/// The one event sent when ClipZero starts.
pub fn track_start(s: &Settings) {
    track("app_started", start_props(s));
}

/// A recording, clip or screenshot failed. Only an error code (like 0x887A0005) found in the
/// message is sent, never the message, which can name files and games.
pub fn track_error(what: &'static str, message: &str) {
    track("recording_error", json!({ "what": what, "code": error_code(message).unwrap_or_default() }));
}

fn error_code(message: &str) -> Option<String> {
    let at = message.find("0x")?;
    let hex: String = message[at + 2..].chars().take_while(char::is_ascii_hexdigit).collect();
    (hex.len() == 8).then(|| format!("0x{}", hex.to_ascii_uppercase()))
}

/// What "Show what's sent" displays: the start event exactly as it would go out, and the others.
pub fn preview(s: &Settings) -> String {
    let start = serde_json::to_string_pretty(&event("app_started", start_props(s), "(random, new each session)")).unwrap_or_default();
    format!(
        "When ClipZero starts:\n{start}\n\n\
         Then one event, with the same system details, each time you:\n\
         • save a clip (clip_saved: its length in seconds)\n\
         • save a screenshot (screenshot_saved)\n\
         • compress a clip (clip_compressed: whether it was automatic)\n\
         • copy a clip to paste it (clip_copied)\n\
         • upload a clip (clip_uploaded)\n\
         • hit a recording, clip or screenshot error (recording_error: which, and an error code like 0x887A0005)\n\n\
         Never sent: file or folder names, game names, hotkeys, storage accounts, error messages, or an ID that identifies you. \
         Aptabase works out a country from the connection and does not keep the IP address."
    )
}

fn event(name: &str, props: Value, session: &str) -> Value {
    json!({
        "timestamp": utc_now(),
        "sessionId": session,
        "eventName": name,
        "systemProps": {
            "isDebug": cfg!(debug_assertions),
            "osName": "Windows",
            "osVersion": windows_version(),
            "appVersion": env!("CARGO_PKG_VERSION"),
            "sdkVersion": concat!("clipzero@", env!("CARGO_PKG_VERSION")),
        },
        "props": props,
    })
}

fn start_props(s: &Settings) -> Value {
    let (vendor, model) = gpu();
    let on = |b: bool| if b { "on" } else { "off" };
    let name = |v: Value| v.as_str().unwrap_or_default().to_string();
    json!({
        "gpu_vendor": vendor,
        "gpu_model": model,
        "resolution": s.height.map_or("native".to_string(), |h| format!("{h}p")),
        "fps": s.fps,
        "bitrate_mbps": s.bitrate_mbps,
        "clip_seconds": s.replay_seconds,
        "encoder": s.encoder,
        "codec": name(serde_json::to_value(s.codec).unwrap_or_default()),
        "capture": name(serde_json::to_value(s.capture).unwrap_or_default()),
        "desktop_mode": on(s.desktop_mode),
        "game_audio": on(s.system_audio),
        "game_sounds_only": on(s.game_audio_only),
        "microphone": on(s.microphone),
        "share_mode": name(serde_json::to_value(s.share_mode).unwrap_or_default()),
        "share_auto": on(s.share_auto),
        "storage_providers": s.providers.iter().filter(|p| p.enabled).count(),
        "auto_upload": on(s.auto_upload),
        "launch_on_startup": on(s.launch_on_startup),
        "theme": if s.light_mode { "light" } else { "dark" },
    })
}

fn session() -> String {
    let mut s = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if !s.as_ref().is_some_and(|(_, last)| now - *last < Duration::from_secs(3600)) {
        // Aptabase's format: Unix seconds followed by 8 random digits.
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        let random = {
            use std::hash::{BuildHasher, Hasher};
            std::collections::hash_map::RandomState::new().build_hasher().finish() % 100_000_000
        };
        *s = Some((format!("{secs}{random:08}"), now));
    }
    let entry = s.as_mut().unwrap();
    entry.1 = now;
    entry.0.clone()
}

fn utc_now() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetSystemTime() };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds)
}

/// "10.0.26100.4061": Windows' build and update revision, from the registry (GetVersionEx lies).
fn windows_version() -> String {
    use windows::{
        Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW},
        core::w,
    };
    const KEY: windows::core::PCWSTR = w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    let mut build = [0u16; 16];
    let mut bytes = size_of_val(&build) as u32;
    let mut ubr = 0u32;
    let mut ubr_bytes = 4u32;
    unsafe {
        if RegGetValueW(HKEY_LOCAL_MACHINE, KEY, w!("CurrentBuildNumber"), RRF_RT_REG_SZ, None, Some(build.as_mut_ptr().cast()), Some(&mut bytes)).is_err() {
            return "10.0".into();
        }
        let _ = RegGetValueW(HKEY_LOCAL_MACHINE, KEY, w!("UBR"), RRF_RT_REG_DWORD, None, Some((&mut ubr as *mut u32).cast()), Some(&mut ubr_bytes));
    }
    let build = String::from_utf16_lossy(&build[..(bytes as usize / 2).saturating_sub(1)]);
    format!("10.0.{build}.{ubr}")
}

/// The vendor and model of the GPU ClipZero records with (the default adapter).
fn gpu() -> (&'static str, String) {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    let desc = unsafe { CreateDXGIFactory1::<IDXGIFactory1>().and_then(|f| f.EnumAdapters1(0)).and_then(|a| a.GetDesc1()) };
    let Ok(d) = desc else { return ("unknown", String::new()) };
    let end = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
    let vendor = match d.VendorId {
        0x10DE => "NVIDIA",
        0x1002 | 0x1022 => "AMD",
        0x8086 => "Intel",
        0x5143 => "Qualcomm",
        0x1414 => "Microsoft",
        _ => "other",
    };
    (vendor, String::from_utf16_lossy(&d.Description[..end]).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_codes_and_payload() {
        assert_eq!(endpoint("A-EU-1234567890"), Some("https://eu.aptabase.com/api/v0/events"));
        assert_eq!(endpoint("A-US-1234567890"), Some("https://us.aptabase.com/api/v0/events"));
        assert_eq!(endpoint("A-SH-1234567890"), None);
        assert_eq!(error_code(r"C:\Games\x.exe: 0x887a0005 device removed").as_deref(), Some("0x887A0005"));
        assert_eq!(error_code("no code in 0x12"), None);
        let e = event("app_started", start_props(&Settings::default()), "1");
        let text = e.to_string();
        assert!(!text.contains(&*Settings::default().clips_dir.to_string_lossy().replace('\\', "\\\\")), "no paths: {text}");
        for v in e["props"].as_object().unwrap().values() {
            assert!(v.is_string() || v.is_number(), "Aptabase takes strings and numbers: {v}");
        }
        assert!(e["systemProps"]["osVersion"].as_str().unwrap().starts_with("10.0."));
        assert_eq!(utc_now().len(), 24);
        assert_eq!(session().len(), session().len());
    }
}
