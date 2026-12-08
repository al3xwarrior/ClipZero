//! Compress & Share: a copy of a clip that fits an upload limit (Discord's, by default), put on
//! the clipboard as a file so it pastes straight into Discord or any chat app with Ctrl+V.
//!
//! Everything runs locally on Media Foundation, which ships with Windows (no new dependency):
//! a source reader decodes the clip, scaling it on the GPU to the planned size; the chosen
//! audio tracks are decoded to PCM and mixed into one track (chat apps play only the first);
//! a sink writer encodes H.264 (on the hardware encoder when there is one) and AAC into an MP4
//! with its index at the front, so it plays while it downloads. The file size is checked
//! afterwards and, if it came out too big, the clip is encoded again at a lower bitrate.
//!
//! Results are cached per clip and settings (see [`Sharer`]), the original is never touched,
//! and the work runs on one low-priority thread that can wait until no game is being recorded.

use std::{
    collections::VecDeque,
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    time::{Duration, SystemTime},
};

use mp4::{MediaType, Mp4Reader, TrackType};
use serde::{Deserialize, Serialize};
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND},
        Media::MediaFoundation::*,
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx, StructuredStorage::PROPVARIANT},
            DataExchange::{CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW, SetClipboardData},
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
            Ole::CF_HDROP,
            Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN},
            Variant::VT_I8,
        },
        UI::Shell::{DROPFILES, DragQueryFileW, HDROP},
    },
    core::{GUID, HSTRING, w},
};

use crate::{capture::Gpu, encoder::sample_bytes, log::log, mux::AUDIO_RATE};

type Error = Box<dyn std::error::Error + Send + Sync>;

/// Target sizes in bytes (1 MB = 1,000,000 bytes, a little under what the services allow).
/// Upload limits change now and then: edit them here. "Custom" follows these in the list.
pub const PRESETS: [(&str, u64); 3] = [("Discord Free", 19_500_000), ("Discord Nitro Basic", 49_500_000), ("Lightweight", 9_500_000)];
/// Index of "Custom" in the preset list.
pub const CUSTOM: usize = PRESETS.len();
pub const MB: f64 = 1_000_000.0;
/// Bumped when the encoding changes, so cached results from older versions are not reused.
const CACHE_VERSION: u64 = 1;
/// Encoding attempts before giving up (the first plus retries at lower bitrates).
const ATTEMPTS: u32 = 4;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Hardware encoder tuned for speed, constant bitrate.
    Fast,
    #[default]
    Balanced,
    /// Slower encoder settings, B-frames, a higher quality bar for the resolution, and a
    /// second pass that spends any size left over by the first.
    Quality,
}

impl Mode {
    pub const ALL: [Mode; 3] = [Mode::Fast, Mode::Balanced, Mode::Quality];
    pub fn label(self) -> &'static str {
        match self {
            Mode::Fast => "Fast",
            Mode::Balanced => "Balanced",
            Mode::Quality => "Maximum Quality",
        }
    }
    /// Bits per pixel per frame below which the resolution or frame rate is lowered.
    fn min_bpp(self) -> f64 {
        match self {
            Mode::Fast => 0.06,
            Mode::Balanced => 0.06,
            Mode::Quality => 0.075,
        }
    }
}

/// The target size of preset `index`, with `custom_mb` for "Custom".
pub fn preset_bytes(index: usize, custom_mb: f64) -> u64 {
    PRESETS.get(index).map_or((custom_mb.clamp(1.0, 4000.0) * MB) as u64, |p| p.1)
}

/// What to make.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub src: PathBuf,
    /// Seconds; `end` <= 0 means to the end of the clip.
    pub start: f64,
    pub end: f64,
    /// Audio tracks to keep, by index; missing entries are kept.
    pub tracks: Vec<bool>,
    pub target: u64,
    pub mode: Mode,
}

impl Request {
    pub fn whole(src: PathBuf, target: u64, mode: Mode) -> Self {
        Self { src, start: 0.0, end: 0.0, tracks: Vec::new(), target, mode }
    }
    fn range(&self, duration: f64) -> (f64, f64) {
        let end = if self.end > 0.0 { self.end.min(duration) } else { duration };
        (self.start.clamp(0.0, end), end)
    }
    fn keeps(&self, track: usize) -> bool {
        self.tracks.get(track).copied().unwrap_or(true)
    }
}

/// A clip's properties, from its MP4 header.
#[derive(Clone, Debug, PartialEq)]
pub struct Probe {
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub size: u64,
    pub tracks: usize,
    /// H.264 video and AAC audio: what Discord and browsers play.
    pub compatible: bool,
}

pub fn probe(path: &Path) -> Result<Probe, Error> {
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    let mp4 = Mp4Reader::read_header(BufReader::new(file), size)?;
    let (mut video, mut tracks, mut compatible) = (None, 0, true);
    let mut ids: Vec<u32> = mp4.tracks().keys().copied().collect();
    ids.sort_unstable();
    for id in ids {
        let t = &mp4.tracks()[&id];
        match t.track_type()? {
            TrackType::Video if video.is_none() => {
                compatible &= t.media_type().ok() == Some(MediaType::H264);
                video = Some((t.width() as u32, t.height() as u32, t.frame_rate(), t.duration().as_secs_f64()));
            }
            TrackType::Audio => {
                tracks += 1;
                compatible &= t.media_type().ok() == Some(MediaType::AAC);
            }
            _ => {}
        }
    }
    let (width, height, fps, duration) = video.ok_or("the clip has no video track")?;
    if duration <= 0.0 || width == 0 || height == 0 {
        return Err("the clip is empty".into());
    }
    Ok(Probe { duration, width, height, fps: if fps > 0.0 { fps } else { 60.0 }, size, tracks, compatible })
}

/// Encoder settings for one attempt.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_bps: u32,
    /// 0 without audio.
    pub audio_bps: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Strategy {
    /// The clip already fits and plays everywhere: share it as it is.
    Original,
    /// It fits once the unwanted audio tracks or the parts outside the range are dropped,
    /// which needs no re-encoding.
    Remux,
    Encode(Plan),
}

impl Strategy {
    /// Expected file size, for the dialog.
    pub fn estimate(&self, p: &Probe, r: &Request) -> u64 {
        let (start, end) = r.range(p.duration);
        let secs = end - start;
        match self {
            Strategy::Original => p.size,
            Strategy::Remux => {
                let kept = (0..p.tracks).filter(|&i| r.keeps(i)).count();
                let audio = (p.tracks - kept) as f64 * crate::mux::AUDIO_BITRATE as f64 / 8.0 * p.duration;
                ((p.size as f64 - audio) * secs / p.duration) as u64
            }
            Strategy::Encode(plan) => (((plan.video_bps + plan.audio_bps) as f64 * secs / 8.0) as u64 + 40_000).min(r.target),
        }
    }
}

pub fn strategy(p: &Probe, r: &Request) -> Result<Strategy, String> {
    let (start, end) = r.range(p.duration);
    let secs = end - start;
    if secs < 0.5 {
        return Err("Choose at least half a second to share.".into());
    }
    let kept = (0..p.tracks).filter(|&i| r.keeps(i)).count();
    // Mixing two or more tracks into one needs re-encoding.
    if p.compatible && kept <= 1 {
        let whole = start < 0.05 && end > p.duration - 0.05;
        let s = if whole && kept == p.tracks { Strategy::Original } else { Strategy::Remux };
        if s.estimate(p, r) as f64 <= r.target as f64 * 0.98 {
            return Ok(s);
        }
    }
    plan(p, secs, kept > 0, r.target, r.mode).map(Strategy::Encode)
}

/// Splits the size budget between audio and video, then picks the largest resolution and frame
/// rate that still get enough bits per pixel for `mode`.
pub fn plan(p: &Probe, secs: f64, audio: bool, target: u64, mode: Mode) -> Result<Plan, String> {
    // 4% for the MP4 index and rate control overshoot, plus 64 KB of fixed overhead.
    let budget = (target as f64 * 8.0 * 0.96 - 64_000.0 * 8.0) / secs;
    let audio_bps = match audio {
        false => 0,
        true if budget > 2_000_000.0 => 128_000,
        true => 96_000,
    };
    // Never more than the original used: that would only make a bigger file.
    let source_video = (p.size as f64 * 8.0 / p.duration - p.tracks as f64 * crate::mux::AUDIO_BITRATE as f64).max(1_000_000.0);
    let video = (budget - audio_bps as f64).min(source_video);
    if video < 150_000.0 {
        return Err(format!("{:.0} seconds don't fit in {:.1} MB. Choose a bigger size or a shorter part.", secs, target as f64 / MB));
    }
    let (width, height, fps) = pick_size(p, video, mode);
    Ok(Plan { width, height, fps, video_bps: video as u32, audio_bps })
}

fn pick_size(p: &Probe, video_bps: f64, mode: Mode) -> (u32, u32, u32) {
    let src_fps = (p.fps.round() as u32).max(1);
    let even = |v: f64| ((v / 2.0).round() as u32 * 2).max(2);
    let mut options = Vec::new();
    for h in [p.height, 1440, 1080, 900, 720, 540, 480, 360] {
        if h > p.height {
            continue;
        }
        for fps in [src_fps, src_fps.min(30)] {
            options.push((even(p.width as f64 * h as f64 / p.height as f64), even(h as f64), fps));
        }
    }
    // Largest first; a lower frame rate counts as 20% smaller, so 720p60 is tried before 1080p30.
    let weight = |&(w, h, f): &(u32, u32, u32)| (w * h * f) as f64 * if f < src_fps { 0.8 } else { 1.0 };
    options.sort_by(|a, b| weight(b).total_cmp(&weight(a)));
    options.dedup();
    let bpp = |&(w, h, f): &(u32, u32, u32)| video_bps / (w as f64 * h as f64 * f as f64);
    *options.iter().find(|o| bpp(o) >= mode.min_bpp()).unwrap_or_else(|| options.last().unwrap())
}

/// A finished copy.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub path: PathBuf,
    pub bytes: u64,
    /// What was done, e.g. "1280 × 720 · 60 fps", for the dialog.
    pub note: String,
    /// Reused from an earlier share.
    pub cached: bool,
}

/// Makes the shareable copy, or finds it in `cache`. `progress` gets the fraction done and the
/// pass number (1 unless the clip had to be encoded again).
pub fn compress(r: &Request, cache: &Path, gpu: Option<&Gpu>, cancel: &AtomicBool, progress: &mut dyn FnMut(f32, u32)) -> Result<Output, Error> {
    let p = probe(&r.src)?;
    let strategy = strategy(&p, r)?;
    if strategy == Strategy::Original {
        return Ok(Output { path: r.src.clone(), bytes: p.size, note: "Already fits, shared as it is".into(), cached: false });
    }
    let dir = cache.join(format!("{:016x}", cache_key(r)?));
    let out = dir.join(r.src.file_name().unwrap_or("clip.mp4".as_ref()));
    if let Ok(found) = probe(&out)
        && found.size <= r.target
    {
        // Keeps it for another retention period.
        let _ = File::options().write(true).open(&out).and_then(|f| f.set_modified(SystemTime::now()));
        return Ok(Output { path: out, bytes: found.size, note: format!("{} × {} · {:.0} fps", found.width, found.height, found.fps), cached: true });
    }
    std::fs::create_dir_all(&dir)?;
    let (start, end) = r.range(p.duration);
    let mut plan = match strategy {
        Strategy::Remux => {
            let keep: Vec<bool> = (0..p.tracks).map(|i| r.keeps(i)).collect();
            match crate::trim::trim(&r.src, &out, start, end, &keep) {
                Ok(_) if std::fs::metadata(&out)?.len() <= r.target => {
                    let bytes = std::fs::metadata(&out)?.len();
                    return Ok(Output { path: out, bytes, note: "No re-encoding needed".into(), cached: false });
                }
                result => {
                    if let Err(e) = result {
                        log(format!("share: copying without re-encoding failed ({e}); encoding instead"));
                    }
                    let _ = std::fs::remove_file(&out);
                    let kept = (0..p.tracks).filter(|&i| r.keeps(i)).count();
                    plan(&p, end - start, kept > 0, r.target, r.mode)?
                }
            }
        }
        Strategy::Encode(plan) => plan,
        Strategy::Original => unreachable!(),
    };

    let part = out.with_extension("mp4.part");
    let mut done: Option<(u64, Plan)> = None;
    let mut gpu = gpu;
    for attempt in 1..=ATTEMPTS {
        let mut step = |f: f32| progress(f, attempt);
        let result = encode(r, &p, &plan, &part, gpu, cancel, &mut step);
        let made = if let Err(e) = &result
            && gpu.is_some()
            && !cancel.load(Ordering::Relaxed)
        {
            // Some drivers can't scale or encode GPU surfaces from the reader: do it in software.
            log(format!("share: GPU pipeline failed ({e}); trying without it"));
            gpu = None;
            encode(r, &p, &plan, &part, None, cancel, &mut step)
        } else {
            result
        }
        .and_then(|()| probe(&part));
        let made = match made {
            Ok(m) => m,
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                // A failed extra Maximum Quality pass still leaves the first pass's good copy.
                if done.is_some() && !cancel.load(Ordering::Relaxed) {
                    log(format!("share: pass {attempt} failed ({e}); keeping pass 1"));
                    break;
                }
                return Err(e);
            }
        };
        log(format!("share: pass {attempt}: {}x{} {} fps {} kbps -> {} bytes (target {})", plan.width, plan.height, plan.fps, plan.video_bps / 1000, made.size, r.target));
        if (made.duration - (end - start)).abs() > 1.5 {
            let _ = std::fs::remove_file(&part);
            if done.is_some() {
                break; // keep pass 1
            }
            return Err(format!("the compressed copy is {:.1} s long instead of {:.1} s", made.duration, end - start).into());
        }
        if made.size <= r.target {
            std::fs::rename(&part, &out)?;
            done = Some((made.size, plan.clone()));
            // Maximum Quality: spend what the first pass left over, if that is a real gain.
            let room = r.target as f64 * 0.95 / made.size as f64;
            if r.mode == Mode::Quality && attempt == 1 && room > 1.15 {
                let more = (plan.video_bps as f64 * room.min(2.0)) as u32;
                let cap = (p.size as f64 * 8.0 / p.duration) as u32;
                if more <= cap {
                    plan.video_bps = more;
                    continue;
                }
            }
            break;
        }
        let _ = std::fs::remove_file(&part);
        if done.is_some() {
            break; // the second Maximum Quality pass overshot: keep the first
        }
        // Too big: lower the bitrate in proportion (and the resolution with it, if needed).
        let video = plan.video_bps as f64 * r.target as f64 * 0.93 / made.size as f64;
        if video < 150_000.0 {
            break;
        }
        let (width, height, fps) = pick_size(&p, video, r.mode);
        plan = Plan { width, height, fps, video_bps: video as u32, ..plan };
    }
    match done {
        Some((bytes, plan)) => Ok(Output { path: out, bytes, note: format!("{} × {} · {} fps", plan.width, plan.height, plan.fps), cached: false }),
        None => Err(format!("couldn't get the clip under {:.1} MB; try a bigger size or a shorter part", r.target as f64 / MB).into()),
    }
}

/// FNV-1a over everything that changes the result, including the clip's size and date.
fn cache_key(r: &Request) -> Result<u64, Error> {
    let meta = std::fs::metadata(&r.src)?;
    let modified = meta.modified()?.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for b in bytes {
            h = (h ^ *b as u64).wrapping_mul(0x100_0000_01b3);
        }
    };
    eat(r.src.to_string_lossy().to_lowercase().as_bytes());
    for v in [CACHE_VERSION, meta.len(), modified, r.start.to_bits(), r.end.to_bits(), r.target, r.mode as u64] {
        eat(&v.to_le_bytes());
    }
    // Trailing "keep" entries are the default, so [true, true] and [] share a result.
    let last = r.tracks.iter().rposition(|k| !k).map_or(0, |i| i + 1);
    eat(&r.tracks[..last].iter().map(|&k| k as u8).collect::<Vec<_>>());
    Ok(h)
}

/// Mixes the audio tracks into one, in order of time. Positions are in frames (one stereo
/// sample) from the start of the range; a track that has not reached a point yet holds back
/// the mix there, so every track is in it.
struct Mixer {
    buf: VecDeque<i32>,
    /// Frame position of `buf[0]`.
    base: i64,
    /// Per track: frames written so far, or None once the track ended.
    ends: Vec<Option<i64>>,
    last: i64,
}

impl Mixer {
    fn new(tracks: usize) -> Self {
        Self { buf: VecDeque::new(), base: 0, ends: vec![Some(0); tracks], last: 0 }
    }

    fn add(&mut self, track: usize, at: i64, pcm: &[i16]) {
        let (mut at, mut pcm) = (at, pcm);
        if at < self.base {
            let skip = ((self.base - at) * 2) as usize;
            if skip >= pcm.len() {
                return;
            }
            pcm = &pcm[skip..];
            at = self.base;
        }
        let offset = ((at - self.base) * 2) as usize;
        if self.buf.len() < offset + pcm.len() {
            self.buf.resize(offset + pcm.len(), 0);
        }
        for (i, s) in pcm.iter().enumerate() {
            self.buf[offset + i] += *s as i32;
        }
        let end = at + pcm.len() as i64 / 2;
        self.last = self.last.max(end);
        if let Some(e) = &mut self.ends[track] {
            *e = (*e).max(end);
        }
    }

    fn finish(&mut self, track: usize) {
        self.ends[track] = None;
    }

    /// Mixed audio that no track can still add to, up to frame `limit`: (start frame, samples).
    fn take(&mut self, limit: i64) -> Option<(i64, Vec<i16>)> {
        let ready = self.ends.iter().flatten().min().copied().unwrap_or(self.last).min(limit);
        let n = ready - self.base;
        if n <= 0 {
            return None;
        }
        let n = (n as usize * 2).min(self.buf.len());
        let out: Vec<i16> = self.buf.drain(..n).map(|s| s.clamp(i16::MIN as i32, i16::MAX as i32) as i16).collect();
        let start = self.base;
        self.base += n as i64 / 2;
        Some((start, out))
    }
}

fn media_type(major: &GUID, subtype: &GUID) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let mt = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, major)?;
        mt.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        Ok(mt)
    }
}

fn video_type(subtype: &GUID, plan: &Plan) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let mt = media_type(&MFMediaType_Video, subtype)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, ((plan.width as u64) << 32) | plan.height as u64)?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, ((plan.fps as u64) << 32) | 1)?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(mt)
    }
}

fn audio_type(subtype: &GUID, avg_bytes: u32) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let mt = media_type(&MFMediaType_Audio, subtype)?;
        mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
        mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
        mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
        mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes)?;
        Ok(mt)
    }
}

fn attributes(n: u32) -> windows::core::Result<IMFAttributes> {
    let mut a = None;
    unsafe { MFCreateAttributes(&mut a, n)? };
    Ok(a.unwrap())
}

/// Rate control and speed/quality knobs, passed to the encoder (through ICodecAPI) by the sink
/// writer. Encoders ignore the ones they don't support.
fn encoder_params(plan: &Plan, mode: Mode) -> windows::core::Result<IMFAttributes> {
    unsafe {
        let a = attributes(6)?;
        let (rc, quality) = match mode {
            Mode::Fast => (eAVEncCommonRateControlMode_CBR, 0),
            Mode::Balanced => (eAVEncCommonRateControlMode_PeakConstrainedVBR, 50),
            Mode::Quality => (eAVEncCommonRateControlMode_PeakConstrainedVBR, 100),
        };
        a.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, rc.0 as u32)?;
        a.SetUINT32(&CODECAPI_AVEncCommonMeanBitRate, plan.video_bps)?;
        a.SetUINT32(&CODECAPI_AVEncCommonMaxBitRate, plan.video_bps.saturating_mul(2))?;
        a.SetUINT32(&CODECAPI_AVEncCommonQualityVsSpeed, quality)?;
        a.SetUINT32(&CODECAPI_AVEncMPVGOPSize, plan.fps * 2)?;
        if mode == Mode::Quality {
            a.SetUINT32(&CODECAPI_AVEncMPVDefaultBPictureCount, 2)?;
        }
        Ok(a)
    }
}

/// Names the step that failed: Media Foundation errors alone are often just "Unspecified error".
fn at(what: &'static str) -> impl Fn(windows::core::Error) -> Error {
    move |e| format!("{what}: {}", e.message()).into()
}

/// One encoding pass into `dst`.
fn encode(r: &Request, p: &Probe, plan: &Plan, dst: &Path, gpu: Option<&Gpu>, cancel: &AtomicBool, progress: &mut dyn FnMut(f32)) -> Result<(), Error> {
    let _ = std::fs::remove_file(dst);
    unsafe {
        let manager = match gpu {
            Some(g) => {
                let (mut token, mut m) = (0, None);
                MFCreateDXGIDeviceManager(&mut token, &mut m)?;
                let m: IMFDXGIDeviceManager = m.unwrap();
                m.ResetDevice(&g.device, token)?;
                Some(m)
            }
            None => None,
        };

        let attrs = attributes(3)?;
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        if let Some(m) = &manager {
            attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, m)?;
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        }
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(r.src.as_os_str()), &attrs)?;
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        let mut vstream = None;
        for i in 0.. {
            let Ok(native) = reader.GetNativeMediaType(i, 0) else { break };
            match native.GetGUID(&MF_MT_MAJOR_TYPE)? {
                t if t == MFMediaType_Video && vstream.is_none() => vstream = Some(i),
                _ => {}
            }
        }
        let vstream = vstream.ok_or("the clip has no video")?;
        // In the file's track order, which the track switches (and trimming) use.
        let audio = crate::player::audio_streams(&r.src).map_err(at("list audio tracks"))?;
        reader.SetCurrentMediaType(vstream, None, &video_type(&MFVideoFormat_NV12, plan)?).map_err(at("reader video type"))?;
        let size = reader.GetCurrentMediaType(vstream)?.GetUINT64(&MF_MT_FRAME_SIZE)?;
        if size != ((plan.width as u64) << 32) | plan.height as u64 {
            return Err("the video processor can't scale to the planned size".into());
        }
        reader.SetStreamSelection(vstream, true)?;
        let selected: Vec<u32> = audio.iter().enumerate().filter(|(i, _)| plan.audio_bps > 0 && r.keeps(*i)).map(|(_, s)| *s).collect();
        for &s in &selected {
            reader.SetCurrentMediaType(s, None, &audio_type(&MFAudioFormat_PCM, AUDIO_RATE * 4)?)?;
            reader.SetStreamSelection(s, true)?;
        }

        let wattrs = attributes(4)?;
        wattrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        wattrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
        if let Some(m) = &manager {
            wattrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, m)?;
        }
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(dst.as_os_str()), None, &wattrs).map_err(at("create sink writer"))?;
        let out = video_type(&MFVideoFormat_H264, plan)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, plan.video_bps)?;
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, if r.mode == Mode::Fast { eAVEncH264VProfile_Main.0 } else { eAVEncH264VProfile_High.0 } as u32)?;
        let vout = writer.AddStream(&out).map_err(at("add video stream"))?;
        writer.SetInputMediaType(vout, &video_type(&MFVideoFormat_NV12, plan)?, &encoder_params(plan, r.mode)?).map_err(at("video encoder input"))?;
        let aout = match selected.is_empty() {
            true => None,
            false => {
                let s = writer.AddStream(&audio_type(&MFAudioFormat_AAC, plan.audio_bps / 8)?).map_err(at("add audio stream"))?;
                writer.SetInputMediaType(s, &audio_type(&MFAudioFormat_PCM, AUDIO_RATE * 4)?, None).map_err(at("audio encoder input"))?;
                Some(s)
            }
        };
        writer.BeginWriting().map_err(at("begin writing"))?;

        let (start, end) = r.range(p.duration);
        let (start, end) = ((start * 1e7) as i64, (end * 1e7) as i64);
        if start > 0 {
            let mut pos = PROPVARIANT::default();
            (*pos.Anonymous.Anonymous).vt = VT_I8;
            (*pos.Anonymous.Anonymous).Anonymous.hVal = start;
            reader.SetCurrentPosition(&GUID::zeroed(), &pos)?;
        }
        let frame = 1e7 / plan.fps as f64;
        // Lowering the frame rate keeps the source frame nearest each output frame time.
        let slack = (1e7 / p.fps / 2.0) as i64;
        let mut next = start as f64;
        let frames = |t: i64| (t as i128 * AUDIO_RATE as i128 / 10_000_000) as i64;
        let limit = frames(end - start);
        let mut mixer = Mixer::new(selected.len());
        let mut open: Vec<u32> = std::iter::once(vstream).chain(selected.iter().copied()).collect();
        let mut reported = -1.0f32;

        let write_audio = |mixer: &mut Mixer, limit: i64| -> Result<(), Error> {
            let Some(s) = aout else { return Ok(()) };
            while let Some((pos, pcm)) = mixer.take(limit) {
                let bytes = pcm.len() * 2;
                let buffer = MFCreateMemoryBuffer(bytes as u32)?;
                let mut ptr = std::ptr::null_mut();
                buffer.Lock(&mut ptr, None, None)?;
                std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, ptr, bytes);
                buffer.Unlock()?;
                buffer.SetCurrentLength(bytes as u32)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buffer)?;
                sample.SetSampleTime(pos * 10_000_000 / AUDIO_RATE as i64)?;
                sample.SetSampleDuration((pcm.len() / 2) as i64 * 10_000_000 / AUDIO_RATE as i64)?;
                writer.WriteSample(s, &sample).map_err(at("write audio"))?;
            }
            Ok(())
        };

        while !open.is_empty() {
            if cancel.load(Ordering::Relaxed) {
                drop(writer);
                let _ = std::fs::remove_file(dst);
                return Err("cancelled".into());
            }
            let (mut index, mut flags, mut ts, mut sample) = (0u32, 0u32, 0i64, None);
            reader.ReadSample(MF_SOURCE_READER_ANY_STREAM.0 as u32, 0, Some(&mut index), Some(&mut flags), Some(&mut ts), Some(&mut sample)).map_err(at("read sample"))?;
            let ended = flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0;
            let mut close = ended || flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0;
            if let Some(s) = sample {
                if index == vstream {
                    if ts >= end {
                        close = true;
                    } else if ts >= start && ts as f64 + slack as f64 >= next {
                        while next <= ts as f64 + slack as f64 {
                            next += frame;
                        }
                        s.SetSampleTime(ts - start)?;
                        s.SetSampleDuration(frame as i64)?;
                        writer.WriteSample(vout, &s).map_err(at("write video"))?;
                        let f = ((ts - start) as f32 / (end - start) as f32).clamp(0.0, 1.0);
                        if f - reported >= 0.01 {
                            reported = f;
                            progress(f);
                        }
                    }
                } else if let Some(track) = selected.iter().position(|&a| a == index) {
                    if ts >= end {
                        close = true;
                    } else {
                        let data = sample_bytes(&s)?;
                        let pcm: Vec<i16> = data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
                        mixer.add(track, frames(ts - start), &pcm);
                        write_audio(&mut mixer, limit)?;
                    }
                }
            }
            if close && let Some(i) = open.iter().position(|&s| s == index) {
                open.remove(i);
                if let Some(track) = selected.iter().position(|&a| a == index) {
                    mixer.finish(track);
                    write_audio(&mut mixer, limit)?;
                }
            }
        }
        write_audio(&mut mixer, limit)?;
        writer.Finalize().map_err(at("finalize"))?;
        progress(1.0);
    }
    Ok(())
}

/// Puts `path` on the clipboard as a file (like Copy in Explorer), so Ctrl+V in Discord,
/// a chat app or a folder attaches or copies it.
pub fn copy_file(owner: HWND, path: &Path) -> windows::core::Result<()> {
    copy_files(owner, &[path])
}

/// [`copy_file`] for several files at once.
pub fn copy_files(owner: HWND, paths: &[&Path]) -> windows::core::Result<()> {
    // Each path null-terminated, then one more null.
    let wide: Vec<u16> = paths.iter().flat_map(|p| p.as_os_str().to_string_lossy().encode_utf16().chain([0]).collect::<Vec<_>>()).chain([0]).collect();
    let header = size_of::<DROPFILES>();
    unsafe {
        OpenClipboard(Some(owner))?;
        let result = (|| {
            EmptyClipboard()?;
            let mem = GlobalAlloc(GMEM_MOVEABLE, header + wide.len() * 2)?;
            let ptr = GlobalLock(mem) as *mut u8;
            let files = DROPFILES { pFiles: header as u32, fWide: true.into(), ..Default::default() };
            std::ptr::write_unaligned(ptr as *mut DROPFILES, files);
            std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr.add(header), wide.len() * 2);
            let _ = GlobalUnlock(mem);
            SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(mem.0)))?;
            // "Copy", not "Cut": a paste into a folder must not move the file.
            let effect = GlobalAlloc(GMEM_MOVEABLE, 4)?;
            *(GlobalLock(effect) as *mut u32) = 1; // DROPEFFECT_COPY
            let _ = GlobalUnlock(effect);
            SetClipboardData(RegisterClipboardFormatW(w!("Preferred DropEffect")), Some(HANDLE(effect.0)))?;
            Ok(())
        })();
        let _ = CloseClipboard();
        result
    }
}

/// Files on the clipboard, so a cached copy that may still be pasted is never deleted.
fn clipboard_files() -> Vec<PathBuf> {
    let mut files = Vec::new();
    unsafe {
        if OpenClipboard(None).is_err() {
            return files;
        }
        if let Ok(h) = GetClipboardData(CF_HDROP.0 as u32) {
            let drop = HDROP(h.0);
            for i in 0..DragQueryFileW(drop, u32::MAX, None) {
                let mut buf = vec![0u16; DragQueryFileW(drop, i, None) as usize + 1];
                let n = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
                files.push(PathBuf::from(String::from_utf16_lossy(&buf[..n])));
            }
        }
        let _ = CloseClipboard();
    }
    files
}

/// Deletes cached copies not used for `keep`, except one on the clipboard.
pub fn clean_cache(cache: &Path, keep: Duration) {
    let Ok(dirs) = std::fs::read_dir(cache) else { return };
    let on_clipboard = clipboard_files();
    let now = SystemTime::now();
    for dir in dirs.flatten().map(|d| d.path()).filter(|d| d.is_dir()) {
        let newest = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|f| f.metadata().ok()?.modified().ok())
            .max()
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let in_use = on_clipboard.iter().any(|f| f.starts_with(&dir));
        if !in_use && now.duration_since(newest).is_ok_and(|age| age > keep) {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => log(format!("share: removed old copy {}", dir.display())),
                Err(e) => log(format!("share: could not remove {}: {e}", dir.display())),
            }
        }
    }
}

/// Where compressed copies are kept: local app data, outside the clips folder (so they never
/// show up as clips) and outside the roaming profile.
pub fn cache_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA").map_or_else(std::env::temp_dir, PathBuf::from).join("ClipZero").join("Shared")
}

pub struct Job {
    pub id: u64,
    pub request: Request,
    /// Wait while a game is being recorded.
    pub defer: bool,
    /// Prepared automatically for a new clip: runs after the jobs someone is waiting for.
    pub auto: bool,
}

pub enum Event {
    Waiting { id: u64 },
    Progress { id: u64, fraction: f32, pass: u32 },
    Done { id: u64, auto: bool, request: Request, result: Result<Output, String> },
}

enum Msg {
    Job(Job),
    Cancel(u64),
    /// A game started or stopped recording.
    Gaming(bool),
    Retention(Duration),
}

/// The compression queue: one low-priority worker thread for the life of the app.
pub struct Sharer {
    tx: Sender<Msg>,
    /// The running job and its cancel flag.
    current: Arc<Mutex<Option<(u64, Arc<AtomicBool>)>>>,
}

impl Sharer {
    pub fn spawn(cache: PathBuf, retention: Duration, sink: impl Fn(Event) + Send + 'static) -> Self {
        let (tx, rx) = channel();
        let current = Arc::new(Mutex::new(None));
        let cur = current.clone();
        std::thread::spawn(move || worker(rx, cur, cache, retention, sink));
        Self { tx, current }
    }

    pub fn start(&self, job: Job) {
        let _ = self.tx.send(Msg::Job(job));
    }

    pub fn cancel(&self, id: u64) {
        if let Some((cur, flag)) = &*self.current.lock().unwrap()
            && *cur == id
        {
            flag.store(true, Ordering::Relaxed);
        }
        let _ = self.tx.send(Msg::Cancel(id));
    }

    pub fn set_gaming(&self, on: bool) {
        let _ = self.tx.send(Msg::Gaming(on));
    }

    pub fn set_retention(&self, keep: Duration) {
        let _ = self.tx.send(Msg::Retention(keep));
    }
}

fn worker(rx: Receiver<Msg>, current: Arc<Mutex<Option<(u64, Arc<AtomicBool>)>>>, cache: PathBuf, mut retention: Duration, sink: impl Fn(Event)) {
    unsafe {
        // Background mode lowers this thread's CPU, disk and memory priority: games come first.
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    }
    clean_cache(&cache, retention);
    let mut queue: VecDeque<Job> = VecDeque::new();
    let mut gaming = false;
    // Created on first use and kept: a D3D11 device takes a moment to create.
    let mut gpu: Option<Option<Gpu>> = None;
    let mut told_waiting = std::collections::HashSet::new();
    let handle = |msg: Msg, queue: &mut VecDeque<Job>, gaming: &mut bool, retention: &mut Duration| match msg {
        Msg::Job(j) => queue.push_back(j),
        Msg::Cancel(id) => {
            if let Some(i) = queue.iter().position(|j| j.id == id) {
                let j = queue.remove(i).unwrap();
                sink(Event::Done { id, auto: j.auto, request: j.request, result: Err("cancelled".into()) });
            }
        }
        Msg::Gaming(g) => *gaming = g,
        Msg::Retention(d) => *retention = d,
    };
    loop {
        // Waits for a message only when nothing can run now.
        let runnable = |q: &VecDeque<Job>, gaming: bool| q.iter().any(|j| !(j.defer && gaming));
        if !runnable(&queue, gaming) {
            for j in queue.iter().filter(|j| told_waiting.insert(j.id)) {
                sink(Event::Waiting { id: j.id });
            }
            match rx.recv() {
                Ok(m) => handle(m, &mut queue, &mut gaming, &mut retention),
                Err(_) => return,
            }
        }
        for m in rx.try_iter() {
            handle(m, &mut queue, &mut gaming, &mut retention);
        }
        // Someone is waiting for manual jobs; automatic ones go last.
        let Some(i) = queue.iter().position(|j| !j.auto && !(j.defer && gaming)).or_else(|| queue.iter().position(|j| !(j.defer && gaming))) else { continue };
        let job = queue.remove(i).unwrap();
        told_waiting.remove(&job.id);
        let flag = Arc::new(AtomicBool::new(false));
        *current.lock().unwrap() = Some((job.id, flag.clone()));
        let gpu = gpu.get_or_insert_with(|| Gpu::new().inspect_err(|e| log(format!("share: no GPU, encoding in software: {e}"))).ok());
        let id = job.id;
        let result = compress(&job.request, &cache, gpu.as_ref(), &flag, &mut |fraction, pass| sink(Event::Progress { id, fraction, pass })).map_err(|e| e.to_string());
        *current.lock().unwrap() = None;
        if let Err(e) = &result {
            log(format!("share: {} failed: {e}", job.request.src.display()));
        }
        sink(Event::Done { id, auto: job.auto, request: job.request, result });
        clean_cache(&cache, retention);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe_1080p(secs: f64, mb: f64, tracks: usize) -> Probe {
        Probe { duration: secs, width: 1920, height: 1080, fps: 60.0, size: (mb * MB) as u64, tracks, compatible: true }
    }

    #[test]
    fn plans_fit_the_budget_and_lower_the_resolution() {
        let p = probe_1080p(30.0, 80.0, 2);
        let plan = plan(&p, 30.0, true, PRESETS[0].1, Mode::Balanced).unwrap();
        let total = (plan.video_bps + plan.audio_bps) as f64 * 30.0 / 8.0;
        assert!(total < PRESETS[0].1 as f64 * 0.97, "{plan:?}");
        assert_eq!((plan.width, plan.height, plan.fps), (1280, 720, 60), "{plan:?}");
        // Maximum Quality wants more bits per pixel; Fast takes fewer.
        let q = super::plan(&p, 30.0, true, PRESETS[0].1, Mode::Quality).unwrap();
        let f = super::plan(&p, 30.0, true, PRESETS[0].1, Mode::Fast).unwrap();
        assert!(q.width * q.height * q.fps <= plan.width * plan.height * plan.fps);
        assert!(f.width * f.height * f.fps >= plan.width * plan.height * plan.fps);
        // A long clip in a small file: low resolution and frame rate, but still valid.
        let long = super::plan(&probe_1080p(120.0, 300.0, 1), 120.0, true, PRESETS[2].1, Mode::Balanced).unwrap();
        assert!(long.height <= 480 && long.width % 2 == 0, "{long:?}");
        // Far too long: refused with a reason.
        assert!(super::plan(&probe_1080p(3600.0, 9000.0, 1), 3600.0, true, PRESETS[2].1, Mode::Balanced).is_err());
        // A big budget never exceeds the source bitrate.
        let big = super::plan(&p, 30.0, true, 4_000_000_000, Mode::Balanced).unwrap();
        assert!(big.video_bps as f64 <= 80.0 * MB * 8.0 / 30.0 && big.height == 1080);
    }

    #[test]
    fn strategies() {
        let r = |target: f64| Request::whole("x.mp4".into(), (target * MB) as u64, Mode::Balanced);
        // Fits and has one track: shared as it is.
        assert_eq!(strategy(&probe_1080p(10.0, 8.0, 1), &r(9.5)), Ok(Strategy::Original));
        // Fits, but two tracks must be mixed: encoded.
        assert!(matches!(strategy(&probe_1080p(10.0, 8.0, 2), &r(9.5)), Ok(Strategy::Encode(_))));
        // Two tracks with one dropped: copied without the other.
        let one = Request { tracks: vec![true, false], ..r(9.5) };
        assert_eq!(strategy(&probe_1080p(10.0, 8.0, 2), &one), Ok(Strategy::Remux));
        // A part of a big clip that fits: copied.
        let part = Request { start: 10.0, end: 15.0, ..r(9.5) };
        assert_eq!(strategy(&probe_1080p(60.0, 60.0, 1), &part), Ok(Strategy::Remux));
        // Not H.264/AAC: encoded even though it fits.
        let other = Probe { compatible: false, ..probe_1080p(10.0, 5.0, 1) };
        assert!(matches!(strategy(&other, &r(9.5)), Ok(Strategy::Encode(_))));
        assert!(strategy(&probe_1080p(10.0, 5.0, 1), &Request { start: 3.0, end: 3.2, ..r(9.5) }).is_err());
    }

    #[test]
    fn mixer_sums_tracks_in_time() {
        let mut m = Mixer::new(2);
        m.add(0, 0, &[100, 100, 100, 100]); // 2 frames
        assert_eq!(m.take(i64::MAX), None, "track 1 has not reached frame 0 yet");
        m.add(1, 1, &[30000, 30000, 7, 7]); // frames 1..3
        assert_eq!(m.take(i64::MAX), Some((0, vec![100, 100, 30100, 30100])));
        m.finish(0);
        assert_eq!(m.take(i64::MAX), Some((2, vec![7, 7])));
        // Audio before the range start is cut; a gap is filled with silence.
        m.add(1, 1, &[1, 1, 2, 2, 3, 3]);
        m.add(1, 5, &[4, 4]);
        m.finish(1);
        assert_eq!(m.take(5), Some((3, vec![3, 3, 0, 0])));
        assert_eq!(m.take(i64::MAX), Some((5, vec![4, 4])));
    }

    #[test]
    fn cache_keys_follow_the_request() {
        let src = std::env::temp_dir().join(format!("clipzero_share_key_{}.mp4", std::process::id()));
        std::fs::write(&src, b"x").unwrap();
        let a = Request::whole(src.clone(), 1, Mode::Balanced);
        let k = cache_key(&a).unwrap();
        assert_eq!(k, cache_key(&Request { tracks: vec![true, true], ..a.clone() }).unwrap());
        assert_ne!(k, cache_key(&Request { tracks: vec![true, false], ..a.clone() }).unwrap());
        assert_ne!(k, cache_key(&Request { mode: Mode::Fast, ..a.clone() }).unwrap());
        std::fs::write(&src, b"xy").unwrap();
        assert_ne!(k, cache_key(&a).unwrap(), "a changed clip is compressed again");
        std::fs::remove_file(src).unwrap();
    }

    /// Encodes a real clip at several sizes. Run with
    /// `$env:CLIPZERO_SHARE_CLIP="C:\path\clip.mp4"; cargo test share -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn compresses_a_real_clip() {
        let src = PathBuf::from(std::env::var("CLIPZERO_SHARE_CLIP").expect("set CLIPZERO_SHARE_CLIP"));
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        }
        let cache = std::env::temp_dir().join(format!("clipzero_share_test_{}", std::process::id()));
        let gpu = Gpu::new().ok();
        let p = probe(&src).unwrap();
        println!("source: {p:?}");
        let cancel = AtomicBool::new(false);
        for (target, mode, tracks) in [(9.5, Mode::Fast, vec![]), (9.5, Mode::Balanced, vec![true, false]), (4.0, Mode::Quality, vec![]), (2.0, Mode::Balanced, vec![false, false])] {
            let r = Request { tracks, ..Request::whole(src.clone(), (target * MB) as u64, mode) };
            let t = std::time::Instant::now();
            let out = match compress(&r, &cache, gpu.as_ref(), &cancel, &mut |_, _| {}) {
                Ok(out) => out,
                // Pure noise at a tiny size can be beyond the encoder: it must fail cleanly.
                Err(e) if e.to_string().contains("try a bigger size") => {
                    println!("{target} MB {mode:?}: refused: {e}");
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            let made = probe(&out.path).unwrap();
            println!("{target} MB {mode:?}: {} bytes, {} in {:.1} s -> {made:?}", out.bytes, out.note, t.elapsed().as_secs_f64());
            assert!(out.bytes <= r.target);
            assert!((made.duration - p.duration).abs() < 1.5);
            assert!(made.tracks <= 1 && made.compatible);
            // The same request again comes from the cache.
            assert!(out.path == src || compress(&r, &cache, gpu.as_ref(), &cancel, &mut |_, _| {}).unwrap().cached);
        }
        // A part of the clip (encoded, from the middle).
        let part = Request { start: 5.0, end: 12.5, ..Request::whole(src.clone(), (2.5 * MB) as u64, Mode::Balanced) };
        let out = compress(&part, &cache, gpu.as_ref(), &cancel, &mut |_, _| {}).unwrap();
        let made = probe(&out.path).unwrap();
        println!("part 5..12.5 s: {} bytes -> {made:?}", out.bytes);
        assert!(out.bytes <= part.target && (made.duration - 7.5).abs() < 0.2, "{made:?}");
        // Cancelling stops the work and leaves nothing behind.
        cancel.store(true, Ordering::Relaxed);
        let r = Request::whole(src.clone(), (3.0 * MB) as u64, Mode::Fast);
        assert!(compress(&r, &cache, gpu.as_ref(), &cancel, &mut |_, _| {}).is_err());
        std::fs::remove_dir_all(cache).unwrap();
    }
}
