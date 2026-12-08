//! Audio capture (WASAPI) and AAC encoding (Media Foundation's AAC encoder).
//!
//! Each source runs on its own thread and produces a continuous 48 kHz stereo
//! AAC stream on the session clock:
//! - silence is generated whenever the device delivers nothing (loopback is
//!   silent when nothing plays, a microphone may be unplugged), and
//! - device timestamps (QPC) are compared with the produced sample count, so
//!   clock drift and gaps are corrected to within `MAX_DRIFT`.
//!
//! Device loss and default-device changes restart capture on the new default
//! device without interrupting the stream. Game-only audio uses process loopback
//! (Windows 10 2004+) and falls back to the whole output device where that fails.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        Foundation::{E_FAIL, HANDLE, PROPERTYKEY, WAIT_OBJECT_0},
        Media::{Audio::*, MediaFoundation::*},
        System::{
            Com::{BLOB, CLSCTX_ALL, IAgileObject, IAgileObject_Impl, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, STGM_READ, StructuredStorage::PROPVARIANT},
            Threading::{CreateEventW, WaitForSingleObject},
            Variant::VT_BLOB,
        },
    },
    core::{GUID, HRESULT, Interface, PCWSTR, Ref, Result},
};

use crate::{
    encoder::sample_bytes,
    mux::{AUDIO_BITRATE, AUDIO_RATE, Packet},
    replay::Replay,
    session::{EventSink, SessionEvent, now_100ns},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Source {
    /// Everything played on the default output device (WASAPI loopback).
    System,
    /// Only what this process and its child processes play (process loopback).
    Game(u32),
    Microphone,
}

const CHANNELS: usize = 2;
/// Larger timestamp/sample-count disagreements are corrected (40 ms).
const MAX_DRIFT: i64 = AUDIO_RATE as i64 * 40 / 1000;
/// Silence is only generated for time at least this old, so it never races real data (150 ms).
const SILENCE_LATENCY: i64 = AUDIO_RATE as i64 * 150 / 1000;

/// Microsoft AAC encoder MFT (CLSID_AACMFTEncoder; not exported by the windows crate).
const CLSID_AAC_ENCODER: GUID = GUID::from_u128(0x93af0c51_2275_45d2_a35b_f2ba21caed00);

/// Active devices for a source as (endpoint id, friendly name).
pub fn list_devices(source: Source) -> Vec<(String, String)> {
    let list = || -> Result<Vec<(String, String)>> {
        unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let flow = if source == Source::System { eRender } else { eCapture };
            let devices = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
            let mut out = Vec::new();
            for i in 0..devices.GetCount()? {
                let device = devices.Item(i)?;
                let id = device.GetId()?;
                let id_str = id.to_string().unwrap_or_default();
                CoTaskMemFree(Some(id.0 as _));
                let name = device.OpenPropertyStore(STGM_READ)?.GetValue(&PKEY_Device_FriendlyName)?.to_string();
                out.push((id_str, name));
            }
            Ok(out)
        }
    };
    list().unwrap_or_default()
}

/// `device`: endpoint id to record from, or None to follow the Windows default device.
pub fn spawn(mut source: Source, device: Option<String>, track: usize, t0: i64, replay: Arc<Mutex<Replay>>, stop: Arc<AtomicBool>, events: EventSink) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name(format!("audio-{source:?}"))
        .spawn(move || {
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let warn = |source: Source, msg: String| events(SessionEvent::Warning(format!("{source:?} audio: {msg}")));
            let encoder = match AacEncoder::new() {
                Ok(e) => e,
                Err(e) => return warn(source, format!("AAC encoder unavailable, track disabled: {e}")),
            };
            let mut feeder = Feeder { encoder, next: 0, t0, out: Vec::new(), track, replay };
            let mut last_error = String::new();
            while !stop.load(Ordering::Relaxed) {
                if let Err(e) = capture_device(source, device.as_deref(), &mut feeder, &stop) {
                    let msg = e.message().to_string();
                    if let Source::Game(_) = source {
                        warn(source, format!("game-only capture unavailable ({msg}); recording all sounds instead"));
                        source = Source::System;
                        continue;
                    }
                    if msg != last_error {
                        warn(source, format!("{msg} (retrying; recording silence meanwhile)"));
                        if source == Source::Microphone
                            && let Some(why) = mic_problem(&e, device.as_deref())
                        {
                            events(SessionEvent::Notice("Microphone not recording".into(), why));
                        }
                        last_error = msg;
                    }
                }
                // Keep the track continuous while no device is available.
                let retry = Instant::now() + Duration::from_secs(2);
                while !stop.load(Ordering::Relaxed) && Instant::now() < retry {
                    std::thread::sleep(Duration::from_millis(100));
                    feeder.catch_up();
                }
            }
        })
        .expect("spawn audio thread")
}

/// Sets a flag when the default device for one direction changes (IMMNotificationClient), so
/// capture follows it without asking Windows every few seconds.
#[windows::core::implement(IMMNotificationClient)]
struct DefaultWatch {
    flow: EDataFlow,
    changed: Arc<AtomicBool>,
}

/// Unregisters the watch when capture from a device ends.
struct WatchGuard(IMMDeviceEnumerator, IMMNotificationClient);

impl Drop for WatchGuard {
    fn drop(&mut self) {
        let _ = unsafe { self.0.UnregisterEndpointNotificationCallback(&self.1) };
    }
}

impl DefaultWatch {
    unsafe fn register(enumerator: &IMMDeviceEnumerator, flow: EDataFlow, changed: Arc<AtomicBool>) -> Result<WatchGuard> {
        let client: IMMNotificationClient = DefaultWatch { flow, changed }.into();
        unsafe { enumerator.RegisterEndpointNotificationCallback(&client)? };
        Ok(WatchGuard(enumerator.clone(), client))
    }
}

impl IMMNotificationClient_Impl for DefaultWatch_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> Result<()> {
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> Result<()> {
        if flow == self.flow && role == eConsole {
            self.changed.store(true, Ordering::Relaxed);
        }
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> Result<()> {
        Ok(())
    }
}

/// Reports that ActivateAudioInterfaceAsync finished. Agile: Windows may call it from any thread.
#[windows::core::implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Activated(isize); // event handle

impl IAgileObject_Impl for Activated_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        let _ = unsafe { windows::Win32::System::Threading::SetEvent(HANDLE(self.0 as _)) };
        Ok(())
    }
}

/// An audio client for what `pid` and its child processes play, whatever device they use.
unsafe fn process_loopback(pid: u32) -> Result<IAudioClient> {
    unsafe {
        let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS { TargetProcessId: pid, ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE },
            },
        };
        // Points at `params` on the stack: the windows crate's Drop (PropVariantClear) would free it.
        let mut prop = std::mem::ManuallyDrop::new(PROPVARIANT::default());
        (*prop.Anonymous.Anonymous).vt = VT_BLOB;
        (*prop.Anonymous.Anonymous).Anonymous.blob = BLOB { cbSize: size_of_val(&params) as u32, pBlobData: &mut params as *mut _ as *mut u8 };
        let done = OwnedHandle(CreateEventW(None, true, false, None)?);
        let handler: IActivateAudioInterfaceCompletionHandler = Activated(done.0.0 as isize).into();
        let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&*prop), &handler)?;
        if WaitForSingleObject(done.0, 5000) != WAIT_OBJECT_0 {
            std::mem::forget(done); // a late callback still signals it
            return Err(windows::core::Error::new(E_FAIL, "process loopback activation timed out"));
        }
        let (mut hr, mut client) = (HRESULT(0), None);
        op.GetActivateResult(&mut hr, &mut client)?;
        hr.ok()?;
        client.ok_or_else(|| windows::core::Error::new(E_FAIL, "process loopback returned no client"))?.cast()
    }
}

/// Captures from the chosen (or current default) device, or from the game, until an error, a
/// default-device change, or stop.
fn capture_device(source: Source, chosen: Option<&str>, feeder: &mut Feeder, stop: &AtomicBool) -> Result<()> {
    unsafe {
        let default_changed = Arc::new(AtomicBool::new(false));
        let (client, _watch): (IAudioClient, _) = match source {
            Source::Game(pid) => (process_loopback(pid)?, None),
            _ => {
                let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let flow = if source == Source::System { eRender } else { eCapture };
                // Following the default device: Windows says when it changes (registered before the
                // device is opened, so a change in between is not missed).
                let watch = match chosen {
                    None => Some(DefaultWatch::register(&enumerator, flow, default_changed.clone())?),
                    Some(_) => None,
                };
                // A chosen device that is unplugged fails here: the caller records silence and retries.
                let device = match chosen {
                    Some(id) => enumerator.GetDevice(&windows::core::HSTRING::from(id))?,
                    None => enumerator.GetDefaultAudioEndpoint(flow, eConsole)?,
                };
                (device.Activate(CLSCTX_ALL, None)?, watch)
            }
        };
        // Ask Windows to convert whatever the device mix format is to 48 kHz 16-bit stereo.
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: AUDIO_RATE,
            nAvgBytesPerSec: AUDIO_RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let mut flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if source != Source::Microphone {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &format, None)?;
        let event: HANDLE = CreateEventW(None, false, false, None)?;
        let _event_guard = OwnedHandle(event);
        client.SetEventHandle(event)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let _stop_guard = StopClient(&client);

        let mut silence = Vec::new();
        while !stop.load(Ordering::Relaxed) {
            // Loopback signals nothing while silent, so wake up periodically to fill silence.
            let _ = WaitForSingleObject(event, 50) == WAIT_OBJECT_0;
            loop {
                if capture.GetNextPacketSize()? == 0 {
                    break;
                }
                let (mut data, mut frames, mut buf_flags, mut qpc) = (std::ptr::null_mut(), 0u32, 0u32, 0u64);
                capture.GetBuffer(&mut data, &mut frames, &mut buf_flags, None, Some(&mut qpc))?;
                let n = frames as usize * CHANNELS;
                let pcm: &[i16] = if buf_flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    silence.resize(n, 0);
                    &silence
                } else {
                    std::slice::from_raw_parts(data as *const i16, n)
                };
                let at = (qpc as i64 - feeder.t0) * AUDIO_RATE as i64 / 10_000_000;
                let result = feeder.feed(at, pcm);
                capture.ReleaseBuffer(frames)?;
                result?;
            }
            feeder.catch_up();
            if default_changed.load(Ordering::Relaxed) {
                return Ok(());
            }
        }
        Ok(())
    }
}

/// A user-facing explanation for a microphone that cannot be opened, if there is one.
pub fn mic_problem(e: &windows::core::Error, device: Option<&str>) -> Option<String> {
    if e.code() == AUDCLNT_E_DEVICE_IN_USE || e.code() == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED {
        let users = mic_users(device);
        let who = if users.is_empty() { "another app".to_string() } else { users.join(", ") };
        Some(format!("Your microphone is taken over by {who}. It records again once {who} is closed (or turn off \"Allow applications to take exclusive control\" for the microphone in Windows sound settings)."))
    } else if e.code() == windows::Win32::Foundation::E_ACCESSDENIED {
        Some("Windows blocks microphone access. Turn on Settings › Privacy & security › Microphone › Let desktop apps access your microphone.".into())
    } else {
        None
    }
}

/// Names of other programs with an active session on the microphone (e.g. "Medal").
pub fn mic_users(device: Option<&str>) -> Vec<String> {
    let find = || -> Result<Vec<String>> {
        unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = match device {
                Some(id) => enumerator.GetDevice(&windows::core::HSTRING::from(id))?,
                None => enumerator.GetDefaultAudioEndpoint(eCapture, eConsole)?,
            };
            let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
            let sessions = manager.GetSessionEnumerator()?;
            let mut names = Vec::new();
            for i in 0..sessions.GetCount()? {
                let Ok(control) = sessions.GetSession(i).and_then(|s| s.cast::<IAudioSessionControl2>()) else { continue };
                let pid = control.GetProcessId().unwrap_or(0);
                if pid == 0 || pid == std::process::id() || control.GetState() != Ok(AudioSessionStateActive) {
                    continue;
                }
                if let Some(path) = crate::games::process_path(pid) {
                    let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
            }
            Ok(names)
        }
    };
    find().unwrap_or_default()
}

/// Microphone test: reports the input level (peak, 0..1) about 20 times a second until
/// `stop`. Returns why the microphone could not be opened, if it could not.
pub fn meter(device: Option<String>, stop: Arc<AtomicBool>, level: impl Fn(f32)) -> std::result::Result<(), String> {
    let run = || -> Result<()> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = match device.as_deref() {
                Some(id) => enumerator.GetDevice(&windows::core::HSTRING::from(id))?,
                None => enumerator.GetDefaultAudioEndpoint(eCapture, eConsole)?,
            };
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = WAVEFORMATEX { wFormatTag: WAVE_FORMAT_PCM as u16, nChannels: CHANNELS as u16, nSamplesPerSec: AUDIO_RATE, nAvgBytesPerSec: AUDIO_RATE * 4, nBlockAlign: 4, wBitsPerSample: 16, cbSize: 0 };
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &format, None)?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            let _stop_guard = StopClient(&client);
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
                let mut peak = 0i32;
                while capture.GetNextPacketSize()? > 0 {
                    let (mut data, mut frames, mut buf_flags) = (std::ptr::null_mut(), 0u32, 0u32);
                    capture.GetBuffer(&mut data, &mut frames, &mut buf_flags, None, None)?;
                    if buf_flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 && !data.is_null() {
                        let pcm = std::slice::from_raw_parts(data as *const i16, frames as usize * CHANNELS);
                        peak = pcm.iter().fold(peak, |m, s| m.max((*s as i32).abs()));
                    }
                    capture.ReleaseBuffer(frames)?;
                }
                level(peak as f32 / 32768.0);
            }
            Ok(())
        }
    };
    run().map_err(|e| mic_problem(&e, device.as_deref()).unwrap_or_else(|| format!("Can't open the microphone: {}", e.message())))
}

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.0) };
    }
}

struct StopClient<'a>(&'a IAudioClient);
impl Drop for StopClient<'_> {
    fn drop(&mut self) {
        let _ = unsafe { self.0.Stop() };
    }
}

/// Aligns PCM whose first frame belongs at sample index `at` with a stream whose
/// next sample is `next`. Returns (silence frames to insert first, frames to drop
/// from the start of the PCM). Disagreements up to `MAX_DRIFT` are tolerated.
fn align(next: i64, at: i64) -> (i64, usize) {
    let diff = at - next;
    if diff > MAX_DRIFT {
        (diff, 0) // gap (device delivered nothing): fill with silence
    } else if diff < -MAX_DRIFT {
        (0, (-diff) as usize) // we are ahead of the device clock: drop the overlap
    } else {
        (0, 0)
    }
}

/// Turns timestamped PCM into a gap-free AAC stream on the session clock.
struct Feeder {
    encoder: AacEncoder,
    /// Session-relative sample index of the next sample to encode.
    next: i64,
    t0: i64,
    out: Vec<Packet>,
    track: usize,
    replay: Arc<Mutex<Replay>>,
}

impl Feeder {
    /// Feeds PCM whose first frame belongs at session sample index `at`.
    fn feed(&mut self, at: i64, pcm: &[i16]) -> Result<()> {
        let (silence, skip) = align(self.next, at);
        self.silence(silence)?;
        self.encode(&pcm[(skip * CHANNELS).min(pcm.len())..])
    }

    /// Generates silence up to shortly before "now" if no audio has arrived.
    fn catch_up(&mut self) {
        let now = (now_100ns() - self.t0) * AUDIO_RATE as i64 / 10_000_000;
        let behind = now - SILENCE_LATENCY - self.next;
        if behind > 0 {
            let _ = self.silence(behind);
        }
    }

    fn silence(&mut self, frames: i64) -> Result<()> {
        static ZEROS: [i16; AUDIO_RATE as usize / 10 * CHANNELS] = [0; AUDIO_RATE as usize / 10 * CHANNELS];
        let zeros = &ZEROS;
        let mut left = frames as usize * CHANNELS;
        while left > 0 {
            let n = left.min(zeros.len());
            self.encode(&zeros[..n])?;
            left -= n;
        }
        Ok(())
    }

    fn encode(&mut self, pcm: &[i16]) -> Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        let pts = self.next * 10_000_000 / AUDIO_RATE as i64;
        self.encoder.encode(pcm, pts, &mut self.out)?;
        self.next += (pcm.len() / CHANNELS) as i64;
        if !self.out.is_empty() {
            let mut replay = self.replay.lock().unwrap();
            for p in self.out.drain(..) {
                replay.push_audio(self.track, p);
            }
        }
        Ok(())
    }
}

/// Synchronous AAC-LC encoder: 48 kHz 16-bit stereo PCM in, raw AAC frames out.
pub struct AacEncoder {
    transform: IMFTransform,
    output_size: u32,
}

impl AacEncoder {
    pub fn new() -> Result<Self> {
        unsafe {
            let transform: IMFTransform = CoCreateInstance(&CLSID_AAC_ENCODER, None, CLSCTX_INPROC_SERVER)?;
            let audio_type = |subtype: &GUID| -> Result<IMFMediaType> {
                let mt = MFCreateMediaType()?;
                mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                mt.SetGUID(&MF_MT_SUBTYPE, subtype)?;
                mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
                mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS as u32)?;
                Ok(mt)
            };
            let input = audio_type(&MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_RATE * 4)?;
            transform.SetInputType(0, &input, 0)?;
            let output = audio_type(&MFAudioFormat_AAC)?;
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_BITRATE / 8)?;
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?; // raw AAC frames, no ADTS headers
            transform.SetOutputType(0, &output, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            let output_size = transform.GetOutputStreamInfo(0)?.cbSize.max(4096);
            Ok(Self { transform, output_size })
        }
    }

    /// Encodes interleaved stereo PCM starting at `pts` (100 ns); complete AAC frames go to `out`.
    pub fn encode(&mut self, pcm: &[i16], pts: i64, out: &mut Vec<Packet>) -> Result<()> {
        unsafe {
            let bytes = pcm.len() * 2;
            let buffer = MFCreateMemoryBuffer(bytes as u32)?;
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, ptr, bytes);
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration((pcm.len() / CHANNELS) as i64 * 10_000_000 / AUDIO_RATE as i64)?;
            self.transform.ProcessInput(0, &sample, 0)?;

            loop {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(Some(s)),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0;
                let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
                let s = std::mem::ManuallyDrop::take(&mut buffers[0].pSample);
                std::mem::ManuallyDrop::drop(&mut buffers[0].pEvents);
                match result {
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    r => r?,
                }
                let s = s.unwrap();
                let data = sample_bytes(&s)?;
                if !data.is_empty() {
                    out.push(Packet { pts: s.GetSampleTime()?, keyframe: true, data: data.into() });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn align_tolerates_jitter_and_corrects_gaps_and_drift() {
        assert_eq!(align(48_000, 48_000), (0, 0));
        assert_eq!(align(48_000, 48_000 + MAX_DRIFT), (0, 0), "at the tolerance limit nothing changes");
        assert_eq!(align(48_000, 48_000 - MAX_DRIFT), (0, 0));
        assert_eq!(align(48_000, 52_800), (4_800, 0), "100 ms gap is filled with silence");
        assert_eq!(align(48_000, 43_200), (0, 4_800), "100 ms ahead drops the overlap");
    }

    /// Captures 2 s of what process CLIPZERO_TEST_PID plays and prints the strength of a 440 Hz and
    /// a 1000 Hz tone, so another process playing the other tone can be shown to be left out.
    #[test]
    #[ignore = "needs a process playing audio"]
    fn game_only_capture() {
        let pid: u32 = std::env::var("CLIPZERO_TEST_PID").expect("set CLIPZERO_TEST_PID").parse().unwrap();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let client = process_loopback(pid).unwrap();
            let format = WAVEFORMATEX { wFormatTag: WAVE_FORMAT_PCM as u16, nChannels: 2, nSamplesPerSec: AUDIO_RATE, nAvgBytesPerSec: AUDIO_RATE * 4, nBlockAlign: 4, wBitsPerSample: 16, cbSize: 0 };
            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &format, None).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            client.SetEventHandle(event).unwrap();
            let capture: IAudioCaptureClient = client.GetService().unwrap();
            client.Start().unwrap();
            let (mut left, mut qpcs) = (Vec::new(), Vec::new());
            let end = Instant::now() + Duration::from_secs(2);
            while Instant::now() < end {
                let _ = WaitForSingleObject(event, 50);
                while capture.GetNextPacketSize().unwrap() > 0 {
                    let (mut data, mut frames, mut flags, mut qpc) = (std::ptr::null_mut(), 0u32, 0u32, 0u64);
                    capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc)).unwrap();
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 {
                        left.extend(std::slice::from_raw_parts(data as *const i16, frames as usize * 2).iter().step_by(2).map(|&s| s as f64));
                    }
                    qpcs.push(qpc as i64);
                    capture.ReleaseBuffer(frames).unwrap();
                }
            }
            client.Stop().unwrap();
            let goertzel = |f: f64| {
                let k = 2.0 * (2.0 * std::f64::consts::PI * f / AUDIO_RATE as f64).cos();
                let (mut s1, mut s2) = (0.0, 0.0);
                for x in &left {
                    (s1, s2) = (x + k * s1 - s2, s1);
                }
                (s1 * s1 + s2 * s2 - k * s1 * s2).sqrt() / left.len().max(1) as f64
            };
            let lag = (now_100ns() - qpcs.last().copied().unwrap_or(0)) as f64 / 1e4;
            println!("{} samples, {} packets, last packet {lag:.0} ms old; 440 Hz {:.1}, 1000 Hz {:.1}", left.len(), qpcs.len(), goertzel(440.0), goertzel(1000.0));
        }
    }

    #[test]
    fn aac_encoder_produces_timed_frames() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        }
        let mut enc = AacEncoder::new().unwrap();
        let mut out = Vec::new();
        // One second in 10 ms chunks, as WASAPI delivers it.
        for i in 0..100i64 {
            enc.encode(&[0i16; 480 * CHANNELS], i * 100_000, &mut out).unwrap();
        }
        // 48000 / 1024 = 46.9 frames per second, minus encoder delay.
        assert!((44..=47).contains(&out.len()), "{} frames", out.len());
        assert!(out.windows(2).all(|w| w[1].pts > w[0].pts));
        let step = out[1].pts - out[0].pts;
        assert!((step - 213_333).abs() <= 1, "frame step {step}");
    }
}
