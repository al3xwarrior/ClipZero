//! In-app clip player.
//!
//! One thread per opened clip: a Media Foundation source reader decodes video
//! (scaled to fit 1280x720, converted to RGB by MF's video processor) and every
//! audio track (48 kHz stereo PCM). Enabled tracks are mixed and played through
//! WASAPI; the audio device's playback position is the clock and video frames are
//! shown when their time comes. Without audio the wall clock is used.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

use slint::{Rgb8Pixel, SharedPixelBuffer};
use windows::{
    Win32::{
        Media::{Audio::*, MediaFoundation::*, timeBeginPeriod, timeEndPeriod},
        System::{
            Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize, StructuredStorage::PROPVARIANT},
            Variant::VT_I8,
        },
    },
    core::{GUID, HSTRING, Interface, Result},
};

use crate::mux::AUDIO_RATE;

const MAX_SIZE: (u32, u32) = (1280, 720);
/// Decoded frames kept ahead of the clock.
const VIDEO_AHEAD: usize = 3;
/// Decoded audio kept ahead per track, and audio queued in the device (frames).
const AUDIO_AHEAD: usize = AUDIO_RATE as usize / 2;
const DEVICE_AHEAD: u32 = AUDIO_RATE / 10;

pub type Frame = SharedPixelBuffer<Rgb8Pixel>;

pub enum Command {
    Play,
    Pause,
    Seek(f64),
    Track(usize, bool),
}

pub enum Event {
    Opened { duration: f64, tracks: usize, width: u32, height: u32, fps: f64 },
    /// A new frame is waiting in [`Player::take_frame`].
    Frame,
    Position { secs: f64, playing: bool },
    Error(String),
}

#[derive(Default)]
struct Slot {
    frame: Mutex<Option<Frame>>,
    pending: AtomicBool,
    /// Frames the window has finished showing, decoded into again: a new 2.7 MB buffer per
    /// frame costs page faults on every first write.
    spare: Mutex<Vec<Frame>>,
}

/// Spare frames kept for reuse (the decode queue plus the one on screen).
const SPARE_FRAMES: usize = 6;

pub struct Player {
    tx: mpsc::Sender<Command>,
    slot: Arc<Slot>,
}

impl Player {
    /// Starts playing `path`; `sink` is called on the player thread.
    pub fn open(path: PathBuf, sink: impl Fn(Event) + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        let slot = Arc::new(Slot::default());
        let s = slot.clone();
        let _ = std::thread::Builder::new().name("player".into()).spawn(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
            timeBeginPeriod(1); // 1 ms waits, so frames are not shown up to 15 ms late
            if let Err(e) = play(&path, &rx, &sink, &s) {
                sink(Event::Error(e.message()));
            }
            timeEndPeriod(1);
            let _ = MFShutdown();
            CoUninitialize();
        });
        Self { tx, slot }
    }

    pub fn send(&self, c: Command) {
        let _ = self.tx.send(c);
    }

    pub fn take_frame(&self) -> Option<Frame> {
        self.slot.pending.store(false, Ordering::Release);
        self.slot.frame.lock().unwrap().take()
    }

    /// Hands back a frame that is no longer shown, to be decoded into again.
    pub fn recycle(&self, frame: Frame) {
        let mut spare = self.slot.spare.lock().unwrap();
        if spare.len() < SPARE_FRAMES {
            spare.push(frame);
        }
    }
}

/// The largest even size with the same aspect ratio within `MAX_SIZE`.
fn fit(w: u32, h: u32) -> (u32, u32) {
    let scale = (MAX_SIZE.0 as f64 / w as f64).min(MAX_SIZE.1 as f64 / h as f64).min(1.0);
    (((w as f64 * scale) as u32 & !1).max(2), ((h as f64 * scale) as u32 & !1).max(2))
}

struct Track {
    stream: u32,
    on: bool,
    eos: bool,
    /// Absolute sample index of `pcm[0]`.
    start: i64,
    pcm: VecDeque<i16>,
}

impl Track {
    fn frames(&self) -> usize {
        self.pcm.len() / 2
    }

    /// Appends PCM that starts at absolute sample `at`: gaps become silence, overlaps are dropped.
    fn push(&mut self, at: i64, data: &[i16]) {
        let end = self.start + self.frames() as i64;
        let skip = ((end - at).max(0) as usize * 2).min(data.len());
        if at > end + 48 {
            self.pcm.extend(std::iter::repeat_n(0, (at - end) as usize * 2));
        }
        self.pcm.extend(&data[skip..]);
    }
}

struct Output {
    client: IAudioClient,
    /// The device position: what has actually been played, unlike written minus queued,
    /// which runs ahead by the output latency (large on Bluetooth) and put video ahead of audio.
    clock: Option<(IAudioClock, u64)>,
    render: IAudioRenderClient,
    size: u32,
    written: i64,
    started: bool,
}

impl Output {
    fn new() -> Result<Self> {
        unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let client: IAudioClient = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?.Activate(CLSCTX_ALL, None)?;
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 2,
                nSamplesPerSec: AUDIO_RATE,
                nAvgBytesPerSec: AUDIO_RATE * 4,
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &format, None)?;
            let clock = client.GetService::<IAudioClock>().ok().and_then(|c| c.GetFrequency().ok().filter(|&f| f > 0).map(|f| (c, f)));
            Ok(Self { size: client.GetBufferSize()?, render: client.GetService()?, clock, client, written: 0, started: false })
        }
    }

    /// Frames played since the last reset.
    fn played(&self) -> i64 {
        let queued = self.written - unsafe { self.client.GetCurrentPadding() }.unwrap_or(0) as i64;
        let mut pos = 0u64;
        match &self.clock {
            Some((c, freq)) if unsafe { c.GetPosition(&mut pos, None) }.is_ok() => ((pos as u128 * AUDIO_RATE as u128 / *freq as u128) as i64).min(queued),
            _ => queued,
        }
    }

    /// Mixes enabled tracks into the device until `DEVICE_AHEAD` is queued.
    fn fill(&mut self, tracks: &mut [Track]) -> Result<()> {
        unsafe {
            let queued = self.client.GetCurrentPadding()?;
            let live: Vec<usize> = tracks.iter().filter(|t| !t.eos).map(Track::frames).collect();
            // Never run ahead of a track still decoding; after its end a track is silent.
            let ready = live.iter().copied().min().unwrap_or_else(|| tracks.iter().map(Track::frames).max().unwrap_or(0));
            let n = (DEVICE_AHEAD.saturating_sub(queued).min(self.size - queued) as usize).min(ready);
            if n > 0 {
                let out = std::slice::from_raw_parts_mut(self.render.GetBuffer(n as u32)? as *mut i16, n * 2);
                out.fill(0);
                for t in tracks.iter_mut() {
                    let take = t.pcm.len().min(n * 2);
                    if t.on {
                        for (o, s) in out.iter_mut().zip(t.pcm.iter()) {
                            *o = o.saturating_add(*s);
                        }
                    }
                    t.pcm.drain(..take);
                    t.start += n as i64;
                }
                self.render.ReleaseBuffer(n as u32, 0)?;
                self.written += n as i64;
            }
            if !self.started && self.written > 0 {
                self.client.Start()?;
                self.started = true;
            }
            Ok(())
        }
    }

    fn pause(&mut self) {
        if self.started {
            let _ = unsafe { self.client.Stop() };
            self.started = false;
        }
    }

    /// Drops queued audio (after a seek).
    fn reset(&mut self) {
        self.pause();
        let _ = unsafe { self.client.Reset() };
        self.written = 0;
    }
}

/// Playback position: `base` plus the audio device's played time while `audio`, otherwise
/// plus the wall-clock time since `since` (no audio device, or the audio already ended).
struct Clock {
    base: f64,
    since: Option<Instant>,
    audio: bool,
}

/// The audio device reports its position in steps (10 ms, and 20 to 100 ms on Bluetooth), and
/// showing frames by those steps makes video judder. This runs on the wall clock between steps,
/// pulled toward each new device position and snapped to it when they drift too far apart.
#[derive(Default)]
struct Smooth {
    /// The last device position seen; None after a reset.
    last: Option<f64>,
    /// (when, position): None until the device first moves, so a device still starting holds the video.
    anchor: Option<(Instant, f64)>,
}

impl Smooth {
    fn at(&mut self, device: f64, now: Instant) -> f64 {
        let run = |a: (Instant, f64)| a.1 + now.saturating_duration_since(a.0).as_secs_f64();
        if self.last != Some(device) {
            if self.last.is_some() {
                let t = match self.anchor.map(run) {
                    Some(w) if (device - w).abs() < 0.1 => w + (device - w) * 0.25,
                    _ => device,
                };
                self.anchor = Some((now, t));
            }
            self.last = Some(device);
        }
        // Capped so a device that stalls (a Bluetooth hiccup) holds the video too.
        self.anchor.map_or(device, |a| run(a).min(device + 0.15))
    }
}

/// A source reader that converts and scales video to RGB32, on the GPU when given a device manager.
unsafe fn open_reader(path: &Path, manager: Option<&IMFDXGIDeviceManager>) -> Result<IMFSourceReader> {
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 4)?;
        let attrs = attrs.unwrap();
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        // Without it the decoder buffers far more frames (~250 MB instead of ~70 MB for 1200p in software).
        attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;
        if let Some(m) = manager {
            attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, m)?;
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        }
        MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs)
    }
}

fn play(path: &Path, rx: &mpsc::Receiver<Command>, sink: &dyn Fn(Event), slot: &Slot) -> Result<()> {
    unsafe {
        // Decoded and scaled on the GPU (DXVA): about a third of the CPU of software decoding, for
        // more memory while a clip is open (the D3D11 device). Software decoding if that fails.
        let gpu = crate::capture::Gpu::new().ok();
        let manager = gpu.as_ref().and_then(|g| {
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager).ok()?;
            let manager = manager?;
            manager.ResetDevice(&g.device, token).ok()?;
            Some(manager)
        });
        let reader = match &manager {
            Some(m) => open_reader(path, Some(m)).or_else(|e| {
                crate::log::log(format!("GPU decoding unavailable ({e}); decoding in software"));
                open_reader(path, None)
            })?,
            None => open_reader(path, None)?,
        };
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;

        let (mut video, mut tracks) = (None, Vec::new());
        for i in 0.. {
            let Ok(native) = reader.GetNativeMediaType(i, 0) else { break };
            match native.GetGUID(&MF_MT_MAJOR_TYPE)? {
                t if t == MFMediaType_Video && video.is_none() => video = Some((i, native)),
                t if t == MFMediaType_Audio => tracks.push(Track { stream: i, on: true, eos: false, start: 0, pcm: VecDeque::new() }),
                _ => {}
            }
        }
        // Track 0 is game audio, track 1 the microphone, as in the file (and as trimming counts them).
        let order = audio_streams(path)?;
        tracks.sort_by_key(|t| order.iter().position(|&s| s == t.stream));
        let (vstream, native) = video.ok_or_else(|| windows::core::Error::new(MF_E_INVALIDMEDIATYPE, "the clip has no video"))?;

        // For frame stepping in the editor; 60 when the file does not say.
        let fps = native.GetUINT64(&MF_MT_FRAME_RATE).ok().map(|r| (r >> 32) as f64 / (r as u32).max(1) as f64).filter(|f| (1.0..=240.0).contains(f)).unwrap_or(60.0);
        let size = native.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (w, h) = fit((size >> 32) as u32, size as u32);
        let mt = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, (w as u64) << 32 | h as u64)?;
        if reader.SetCurrentMediaType(vstream, None, &mt).is_err() {
            // Scaling not supported here: convert only, and let the UI scale.
            mt.DeleteItem(&MF_MT_FRAME_SIZE)?;
            reader.SetCurrentMediaType(vstream, None, &mt)?;
        }
        reader.SetStreamSelection(vstream, true)?;
        let current = reader.GetCurrentMediaType(vstream)?;
        let size = current.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let (w, h) = ((size >> 32) as u32, size as u32);
        let stride = current.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| s as i32).unwrap_or(w as i32 * 4);

        let mut out = if tracks.is_empty() { None } else { Output::new().ok() };
        if out.is_some() {
            for t in &tracks {
                let mt = MFCreateMediaType()?;
                mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
                mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
                mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_RATE * 4)?;
                reader.SetCurrentMediaType(t.stream, None, &mt)?;
                reader.SetStreamSelection(t.stream, true)?;
            }
        }
        // No audio device: play silently on the wall clock (tracks stay listed, not decoded).

        let duration = reader
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            .map_or(0, |v| v.Anonymous.Anonymous.Anonymous.uhVal) as f64
            / 1e7;
        sink(Event::Opened { duration, tracks: tracks.len(), width: w, height: h, fps });

        let read = |stream: u32| -> Result<Option<(i64, IMFSample)>> {
            let (mut flags, mut sample) = (0u32, None);
            reader.ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return Ok(None);
            }
            Ok(Some(match sample {
                Some(s) => (s.GetSampleTime()?, s),
                None => (-1, MFCreateSample()?), // stream tick: no data
            }))
        };
        let spare = || slot.spare.lock().unwrap().pop();
        let present = |frame: Frame| {
            // A frame the window never took (it was busy) can be reused right away.
            if let Some(old) = slot.frame.lock().unwrap().replace(frame) {
                let mut spare = slot.spare.lock().unwrap();
                if spare.len() < SPARE_FRAMES {
                    spare.push(old);
                }
            }
            if !slot.pending.swap(true, Ordering::AcqRel) {
                sink(Event::Frame);
            }
        };

        let mut frames: VecDeque<(f64, Frame)> = VecDeque::new();
        let mut video_eos = false;
        let mut playing = true;
        let mut clock = Clock { base: 0.0, since: Some(Instant::now()), audio: out.is_some() };
        // After a seek: frames before this time are decoded but not shown; one is shown even when paused.
        let mut seek_to: Option<f64> = Some(0.0);
        let mut last_report = Instant::now() - Duration::from_secs(1);
        let mut reported = (f64::NAN, false);
        let mut smooth = Smooth::default();

        loop {
            let now = |clock: &Clock, out: &Option<Output>, smooth: &mut Smooth| match out {
                Some(o) if clock.audio => clock.base + smooth.at(o.played() as f64 / AUDIO_RATE as f64, Instant::now()),
                _ => clock.base + clock.since.map_or(0.0, |s| s.elapsed().as_secs_f64()),
            };
            let wait = match (playing, frames.front()) {
                (true, Some((t, _))) => ((t - now(&clock, &out, &mut smooth)) * 1000.0).clamp(1.0, 10.0) as u64,
                (true, None) => 2,
                (false, _) => 50,
            };
            let mut cmds = Vec::new();
            match rx.recv_timeout(Duration::from_millis(wait)) {
                Ok(c) => cmds.push(c),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            cmds.extend(rx.try_iter());
            // Only the last of several queued seeks matters (dragging the timeline).
            let last_seek = cmds.iter().rposition(|c| matches!(c, Command::Seek(_)));
            for (i, c) in cmds.into_iter().enumerate() {
                match c {
                    Command::Play if !playing => {
                        playing = true;
                        if video_eos && frames.is_empty() && seek_to.is_none() && now(&clock, &out, &mut smooth) >= duration - 0.05 {
                            seek_to = Some(0.0); // replay from the start
                        } else {
                            clock.since = Some(Instant::now());
                        }
                    }
                    Command::Pause if playing => {
                        playing = false;
                        match &mut out {
                            // Audio queued in the device stays there; resuming continues from it.
                            Some(o) if clock.audio => {
                                o.pause();
                                smooth = Smooth::default(); // the device stops; so must the extrapolation
                            }
                            _ => clock = Clock { base: now(&clock, &out, &mut smooth), since: None, audio: false },
                        }
                    }
                    Command::Seek(t) if Some(i) == last_seek => seek_to = Some(t.clamp(0.0, duration.max(0.0))),
                    Command::Track(i, on) => {
                        if let Some(t) = tracks.get_mut(i) {
                            t.on = on;
                        }
                    }
                    _ => {}
                }
            }

            if let Some(t) = seek_to {
                let mut pos = PROPVARIANT::default();
                (*pos.Anonymous.Anonymous).vt = VT_I8;
                (*pos.Anonymous.Anonymous).Anonymous.hVal = (t * 1e7) as i64;
                reader.SetCurrentPosition(&GUID::zeroed(), &pos)?;
                frames.clear();
                video_eos = false;
                clock = Clock { base: t, since: playing.then(Instant::now), audio: out.is_some() };
                smooth = Smooth::default();
                let at = (t * AUDIO_RATE as f64) as i64;
                for tr in &mut tracks {
                    tr.pcm.clear();
                    tr.eos = false;
                    tr.start = at;
                }
                if let Some(o) = &mut out {
                    o.reset();
                }
                // Decode up to the target; the last frame before it is kept for seeks past the end.
                let mut shown = None;
                while !video_eos {
                    match read(vstream)? {
                        None => video_eos = true,
                        Some((pts, _)) if pts < 0 => {}
                        Some((pts, s)) => {
                            let secs = pts as f64 / 1e7;
                            let frame = to_frame(&s, w, h, stride, spare())?;
                            if secs + 0.008 >= t {
                                frames.push_back((secs, frame));
                                break;
                            }
                            shown = Some(frame);
                        }
                    }
                }
                match (frames.front(), shown) {
                    (Some((_, f)), _) => present(f.clone()),
                    (None, Some(f)) => present(f),
                    _ => {}
                }
                if !playing {
                    frames.pop_front(); // already shown
                }
                seek_to = None;
            }

            // Decode ahead.
            while frames.len() < VIDEO_AHEAD && !video_eos {
                match read(vstream)? {
                    None => video_eos = true,
                    Some((pts, _)) if pts < 0 => {}
                    Some((pts, s)) => frames.push_back((pts as f64 / 1e7, to_frame(&s, w, h, stride, spare())?)),
                }
            }
            if out.is_some() {
                for tr in tracks.iter_mut() {
                    while !tr.eos && tr.frames() < AUDIO_AHEAD {
                        match read(tr.stream)? {
                            None => tr.eos = true,
                            Some((pts, _)) if pts < 0 => {}
                            Some((pts, s)) => {
                                let buf = s.ConvertToContiguousBuffer()?;
                                let (mut p, mut len) = (std::ptr::null_mut(), 0);
                                buf.Lock(&mut p, None, Some(&mut len))?;
                                let pcm = std::slice::from_raw_parts(p as *const i16, len as usize / 2);
                                tr.push((pts as i128 * AUDIO_RATE as i128 / 10_000_000) as i64, pcm);
                                buf.Unlock()?;
                            }
                        }
                    }
                }
            }

            if playing {
                if let Some(o) = &mut out {
                    o.fill(&mut tracks)?;
                }
                let t = now(&clock, &out, &mut smooth);
                let mut due = None;
                while frames.front().is_some_and(|(pts, _)| *pts <= t) {
                    due = frames.pop_front();
                }
                if let Some((_, f)) = due {
                    present(f);
                }
                // Audio may end before the last frames: the wall clock takes over from there.
                if clock.audio && out.as_ref().is_some_and(|o| tracks.iter().all(|t| t.eos && t.pcm.is_empty()) && o.played() >= o.written) {
                    clock = Clock { base: t, since: Some(Instant::now()), audio: false };
                }
                if video_eos && frames.is_empty() {
                    playing = false;
                    clock = Clock { base: duration.max(t), since: None, audio: false };
                    if let Some(o) = &mut out {
                        o.reset();
                    }
                }
            }

            let t = now(&clock, &out, &mut smooth);
            if (t, playing) != reported && (last_report.elapsed() > Duration::from_millis(100) || playing != reported.1) {
                sink(Event::Position { secs: t, playing });
                reported = (t, playing);
                last_report = Instant::now();
            }
        }
    }
}

/// Source reader stream indexes of the audio tracks, in the file's track order: the order the
/// track switches and trimming use (ClipZero writes game audio, then the microphone). Media
/// Foundation lists MP4 tracks in its own order (reversed, in practice), so each stream is
/// matched to its track by its compressed frames. Identical tracks match either way, which is fine.
pub(crate) fn audio_streams(path: &Path) -> Result<Vec<u32>> {
    let hash = |bytes: &[u8]| bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x100_0000_01b3));
    unsafe {
        // Compressed data as stored: no decoder is loaded.
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None)?;
        reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        let mut streams: Vec<(u32, Vec<u64>)> = Vec::new();
        for i in 0.. {
            let Ok(t) = reader.GetNativeMediaType(i, 0) else { break };
            if t.GetGUID(&MF_MT_MAJOR_TYPE)? == MFMediaType_Audio {
                streams.push((i, Vec::new()));
            }
        }
        if streams.len() < 2 {
            return Ok(streams.into_iter().map(|s| s.0).collect());
        }
        // All at once: the source reads the file once, in order.
        for (s, _) in &streams {
            reader.SetStreamSelection(*s, true)?;
        }
        let mut open = streams.len();
        while open > 0 {
            let (mut index, mut flags, mut sample) = (0u32, 0u32, None);
            reader.ReadSample(MF_SOURCE_READER_ANY_STREAM.0 as u32, 0, Some(&mut index), Some(&mut flags), None, Some(&mut sample))?;
            let Some((_, frames)) = streams.iter_mut().find(|(s, _)| *s == index) else { continue };
            if let Some(s) = sample {
                frames.push(hash(&crate::encoder::sample_bytes(&s)?));
            }
            if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 | MF_SOURCE_READERF_ERROR.0) as u32 != 0 {
                open -= 1;
            }
        }
        let tracks = (|| -> Option<Vec<Vec<u64>>> {
            let file = std::fs::File::open(path).ok()?;
            let size = file.metadata().ok()?.len();
            let mut mp4 = mp4::Mp4Reader::read_header(std::io::BufReader::new(file), size).ok()?;
            let mut ids: Vec<u32> = mp4.tracks().iter().filter(|(_, t)| t.track_type().ok() == Some(mp4::TrackType::Audio)).map(|(id, _)| *id).collect();
            ids.sort_unstable();
            ids.into_iter().map(|id| (1..=mp4.tracks()[&id].sample_count()).map(|s| Some(hash(&mp4.read_sample(id, s).ok()??.bytes))).collect()).collect()
        })();
        // The two sides may differ in their last frames: compare the frames both have.
        let same = |a: &[u64], b: &[u64]| {
            let n = a.len().min(b.len());
            n > 0 && a[..n] == b[..n]
        };
        let mut order = Vec::new();
        for t in tracks.iter().flatten() {
            match streams.iter().find(|(s, f)| !order.contains(s) && same(f, t)) {
                Some((s, _)) => order.push(*s),
                None => break,
            }
        }
        if order.len() == streams.len() {
            return Ok(order);
        }
        crate::log::log(format!("could not match the audio tracks of {}; assuming reversed order", path.display()));
        Ok(streams.iter().rev().map(|s| s.0).collect())
    }
}

/// `count` small frames spread evenly over the clip (each the keyframe at or before its time),
/// `height` px tall, for the editor's trim strip and the cards' hover preview.
pub fn filmstrip(path: &Path, count: usize, height: u32) -> Result<Vec<Frame>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
        let result = (|| {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.unwrap();
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs)?;
            let vs = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(vs, true)?;
            let size = reader.GetNativeMediaType(vs, 0)?.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (sw, sh) = ((size >> 32) as u32, (size as u32).max(1));
            let w = ((sw as u64 * height as u64 / sh as u64) as u32 & !1).max(2);
            let mt = MFCreateMediaType()?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            mt.SetUINT64(&MF_MT_FRAME_SIZE, (w as u64) << 32 | height as u64)?;
            if reader.SetCurrentMediaType(vs, None, &mt).is_err() {
                mt.DeleteItem(&MF_MT_FRAME_SIZE)?;
                reader.SetCurrentMediaType(vs, None, &mt)?;
            }
            let current = reader.GetCurrentMediaType(vs)?;
            let size = current.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (w, h) = ((size >> 32) as u32, size as u32);
            let stride = current.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| s as i32).unwrap_or(w as i32 * 4);
            let duration = reader
                .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
                .map_or(0, |v| v.Anonymous.Anonymous.Anonymous.uhVal) as f64
                / 1e7;

            let mut frames = Vec::with_capacity(count);
            for i in 0..count {
                let mut pos = PROPVARIANT::default();
                (*pos.Anonymous.Anonymous).vt = VT_I8;
                (*pos.Anonymous.Anonymous).Anonymous.hVal = (duration * (i as f64 + 0.5) / count as f64 * 1e7) as i64;
                reader.SetCurrentPosition(&GUID::zeroed(), &pos)?;
                loop {
                    let (mut flags, mut sample) = (0u32, None);
                    reader.ReadSample(vs, 0, None, Some(&mut flags), None, Some(&mut sample))?;
                    if let Some(s) = sample {
                        frames.push(to_frame(&s, w, h, stride, None)?);
                        break;
                    }
                    if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                        break;
                    }
                }
            }
            Ok(frames)
        })();
        let _ = MFShutdown();
        CoUninitialize();
        result
    }
}

/// Copies a decoded RGB32 (BGRX) sample into an RGB frame, reusing `reuse` if it fits. A reused
/// frame still referenced elsewhere is copied on write, so it is never changed under a reader.
unsafe fn to_frame(sample: &IMFSample, w: u32, h: u32, stride: i32, reuse: Option<Frame>) -> Result<Frame> {
    unsafe {
        let buf = sample.GetBufferByIndex(0)?;
        let mut frame = reuse.filter(|f| (f.width(), f.height()) == (w, h)).unwrap_or_else(|| Frame::new(w, h));
        let dst = frame.make_mut_bytes();
        let copy = |src: *const u8, pitch: i32, dst: &mut [u8]| {
            for y in 0..h as usize {
                let row = std::slice::from_raw_parts(src.offset(y as isize * pitch as isize), w as usize * 4);
                for (d, s) in dst[y * w as usize * 3..(y + 1) * w as usize * 3].as_chunks_mut::<3>().0.iter_mut().zip(row.as_chunks::<4>().0) {
                    *d = [s[2], s[1], s[0]];
                }
            }
        };
        if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
            let (mut p, mut pitch) = (std::ptr::null_mut(), 0);
            b2.Lock2D(&mut p, &mut pitch)?;
            copy(p, pitch, dst);
            b2.Unlock2D()?;
        } else {
            let (mut p, mut len) = (std::ptr::null_mut(), 0);
            buf.Lock(&mut p, None, Some(&mut len))?;
            // A negative default stride means bottom-up rows.
            let first = if stride < 0 { p.offset((h as isize - 1) * -stride as isize) } else { p };
            if (len as usize) >= h as usize * stride.unsigned_abs() as usize {
                copy(first, stride, dst);
            }
            buf.Unlock()?;
        }
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_and_aligns_tracks() {
        assert_eq!(fit(1920, 1080), (1280, 720));
        assert_eq!(fit(2560, 1080), (1280, 540));
        assert_eq!(fit(800, 600), (800, 600));
        let mut t = Track { stream: 0, on: true, eos: false, start: 100, pcm: VecDeque::new() };
        t.push(90, &[1; 40]); // starts 10 frames early: those are dropped
        assert_eq!((t.start, t.frames()), (100, 10));
        t.push(210, &[2; 4]); // 100-frame gap: filled with silence
        assert_eq!(t.frames(), 112);
        assert_eq!(t.pcm[20], 0);
        t.push(212, &[3; 4]); // contiguous
        assert_eq!(t.frames(), 114);
    }

    #[test]
    fn smooths_a_stepping_device_clock() {
        let (start, mut s) = (Instant::now(), Smooth::default());
        let mut prev = 0.0;
        for ms in 0..2000u64 {
            // The device position updates every 40 ms (Bluetooth-like); the video should still move every ms.
            let device = (ms / 40 * 40) as f64 / 1000.0;
            let t = s.at(device, start + Duration::from_millis(ms));
            let truth = ms as f64 / 1000.0;
            if ms > 100 {
                assert!((t - prev) < 0.003 && t >= prev - 0.003, "jump at {ms}: {prev} -> {t}");
                assert!((t - truth).abs() < 0.05, "off at {ms}: {t} vs {truth}");
            }
            prev = t;
        }
        // A stalled device holds the video within 150 ms.
        assert!(s.at(1.96, start + Duration::from_millis(3000)) <= 1.96 + 0.15);
    }

    /// Plays a real recording: `cargo test --lib player -- --ignored`, with CLIPZERO_TEST_CLIP set to an .mp4.
    #[test]
    #[ignore]
    fn plays_seeks_and_ends() {
        let clip = std::env::var("CLIPZERO_TEST_CLIP").expect("CLIPZERO_TEST_CLIP");
        let (tx, rx) = mpsc::channel();
        let p = Player::open(clip.into(), move |e| {
            let _ = tx.send(e);
        });
        let mut mon = crate::diag::ProcessMonitor::new();
        let started = Instant::now();
        let (mut duration, mut frames, mut last, mut size) = (0.0, 0, 0.0, (0, 0));
        let mut seeked = false;
        let mut paused_at = None;
        let mut resumed = false;
        loop {
            let event = match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(e) => e,
                Err(_) => {
                    // A paused player sends nothing: resume after 0.5 s.
                    assert!(started.elapsed() < Duration::from_secs(15), "player stalled");
                    if !resumed && paused_at.is_some_and(|t: Instant| t.elapsed() > Duration::from_millis(500)) {
                        p.send(Command::Play);
                        resumed = true;
                    }
                    continue;
                }
            };
            match event {
                Event::Opened { duration: d, tracks, width, height, .. } => {
                    println!("opened: {d:.2}s, {tracks} audio tracks, {width}x{height}");
                    (duration, size) = (d, (width, height));
                }
                Event::Frame => {
                    if let Some(f) = p.take_frame() {
                        assert_eq!((f.width(), f.height()), size);
                        frames += 1;
                    }
                }
                Event::Position { secs, playing } => {
                    if !seeked && secs > 1.0 {
                        // Jump near the end while playing, mute a track, then pause and resume once.
                        p.send(Command::Seek(duration - 2.0));
                        p.send(Command::Track(0, false));
                        seeked = true;
                    } else if seeked && paused_at.is_none() && secs > duration - 1.5 && secs < duration - 0.5 {
                        p.send(Command::Pause);
                        paused_at = Some(Instant::now());
                        let m = mon.sample();
                        println!("while playing: {:.1}% CPU (whole machine), {:.0} MB private", m.cpu_percent, m.private_mb);
                    }
                    if resumed && !playing && secs >= duration - 0.05 {
                        break;
                    }
                    last = secs;
                }
                Event::Error(e) => panic!("{e}"),
            }
        }
        let wall = started.elapsed().as_secs_f64();
        println!("{frames} frames shown, ended after {wall:.2}s wall, last position {last:.2}");
        assert!(duration > 3.0 && frames > 30);
        // 1 s + 2 s played + 0.5 s paused, plus seek/decode latency (and up to ~1 s creating the
        // GPU device on a cold start).
        assert!((3.4..6.0).contains(&wall), "wall {wall}");
    }
}
