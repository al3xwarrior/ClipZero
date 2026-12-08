//! Hardware H.264 / HEVC / AV1 encoding through a Media Foundation encoder MFT.
//!
//! One code path covers NVIDIA NVENC, AMD AMF and Intel Quick Sync: each vendor
//! ships a hardware MFT, and we pick the one bound to our D3D11 adapter.
//! The BGRA capture texture is converted/scaled to NV12 on the GPU by the
//! D3D11 video processor and handed to the encoder as a GPU surface; frames are
//! never copied to system memory. Only the compressed bitstream reaches the CPU.

use std::{mem::ManuallyDrop, ptr::null_mut, sync::Mutex};

use windows::{
    Win32::{
        Foundation::{LUID, RECT},
        Graphics::{
            Direct3D11::*,
            Dxgi::{Common::*, IDXGIDevice},
        },
        Media::MediaFoundation::*,
        System::{
            Com::CoTaskMemFree,
            Variant::{VARIANT, VT_UI4},
        },
    },
    core::{GUID, Interface, PWSTR, Result},
};

use crate::{
    capture::{Gpu, Latest},
    mux::{Codec, Packet},
};

#[derive(Clone, Debug)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    /// "auto", or a case-insensitive part of the encoder's name (e.g. "NVIDIA", "Quick Sync").
    pub preferred: String,
    pub codec: Codec,
}

/// Media Foundation subtype and 8-bit 4:2:0 profile for a codec.
fn codec_type(codec: Codec) -> (GUID, u32) {
    match codec {
        Codec::H264 => (MFVideoFormat_H264, eAVEncH264VProfile_High.0 as u32),
        Codec::Hevc => (MFVideoFormat_HEVC, eAVEncH265VProfile_Main_420_8.0 as u32),
        Codec::Av1 => (MFVideoFormat_AV1, eAVEncAV1VProfile_Main_420_8.0 as u32),
    }
}

fn count_mfts(category: GUID, flags: MFT_ENUM_FLAG, input: Option<GUID>, output: Option<GUID>) -> usize {
    let info = |g: GUID| MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: g };
    let (input, output) = (input.map(info), output.map(info));
    unsafe {
        let mut list: *mut Option<IMFActivate> = null_mut();
        let mut count = 0;
        if MFTEnumEx(category, flags, input.as_ref().map(|i| i as *const _), output.as_ref().map(|o| o as *const _), &mut list, &mut count).is_err() {
            return 0;
        }
        for i in 0..count as usize {
            drop((*list.add(i)).take());
        }
        CoTaskMemFree(Some(list as _));
        count as usize
    }
}

/// Codecs this PC can record (a hardware encoder) and play back (any decoder: the player,
/// thumbnails and sharing decode through Media Foundation). H.264 is always listed.
pub fn available_codecs() -> Vec<Codec> {
    // Checked once: the settings page asks on every change.
    static CODECS: std::sync::OnceLock<Vec<Codec>> = std::sync::OnceLock::new();
    CODECS.get_or_init(find_codecs).clone()
}

fn find_codecs() -> Vec<Codec> {
    Codec::ALL
        .into_iter()
        .filter(|&c| {
            let subtype = codec_type(c).0;
            c == Codec::H264
                || (count_mfts(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, Some(MFVideoFormat_NV12), Some(subtype)) > 0
                    && count_mfts(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_ALL, Some(subtype), None) > 0)
        })
        .collect()
}

/// NV12 input surfaces (~4 MB each at 1080p) are cycled round-robin. We start with
/// MIN_SLOTS and add one whenever fewer than two spare surfaces remain beyond the frames
/// still in the encoder (Intel Quick Sync keeps at most 2), up to MAX_SLOTS.
/// shortcut: a surface counts as free once its frame's packet came out; switch to IMFTrackedSample if corrupted frames ever appear.
const MIN_SLOTS: usize = 4;
const MAX_SLOTS: usize = 8;
/// Longest gap between keyframes (100 ns): the replay buffer drops whole GOPs.
const KEY_INTERVAL: i64 = 20_000_000;

pub struct HwEncoder {
    pub name: String,
    /// Parameter sets from the output media type, if the encoder publishes them.
    pub sequence_header: Option<Vec<u8>>,
    cfg: EncoderConfig,
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    _manager: IMFDXGIDeviceManager,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    /// Input view for the current source texture and the generation it belongs to.
    input: Option<(u64, ID3D11VideoProcessorInputView)>,
    slots: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next_slot: usize,
    /// Frames given to the encoder and packets received back (one per frame, no B-frames).
    submitted: u64,
    received: u64,
    pending_input: u32,
    provides_samples: bool,
    output_size: u32,
    codec: Option<ICodecAPI>,
    /// Time (100 ns) of the last keyframe, or of the last forced one still on its way. Keyframes
    /// are forced by time, not frame count, because repeated frames are skipped.
    last_key: i64,
}

impl HwEncoder {
    pub fn new(gpu: &Gpu, cfg: EncoderConfig) -> Result<Self> {
        unsafe {
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager: IMFDXGIDeviceManager = manager.unwrap();
            manager.ResetDevice(&gpu.device, token)?;

            let luid = gpu.device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?.AdapterLuid;
            let (name, transform) = open_encoder(luid, &manager, &cfg)?;
            let events: IMFMediaEventGenerator = transform.cast()?;
            let (video_device, video_context, enumerator, processor) = create_processor(gpu, &cfg)?;

            let mut enc = Self {
                name,
                sequence_header: None,
                cfg,
                codec: transform.cast().ok(),
                last_key: 0,
                transform,
                events,
                _manager: manager,
                video_device,
                video_context,
                enumerator,
                processor,
                input: None,
                slots: Vec::with_capacity(MAX_SLOTS),
                next_slot: 0,
                submitted: 0,
                received: 0,
                pending_input: 0,
                provides_samples: false,
                output_size: 0,
            };
            for _ in 0..MIN_SLOTS {
                enc.add_slot()?;
            }
            enc.read_stream_info()?;
            enc.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            enc.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(enc)
        }
    }

    /// True when the encoder has asked for at least one more input frame.
    pub fn ready(&self) -> bool {
        self.pending_input > 0
    }

    /// Handles pending encoder events without blocking; finished packets go to `out`.
    #[allow(non_upper_case_globals)]
    pub fn poll(&mut self, out: &mut Vec<Packet>) -> Result<()> {
        loop {
            let event = match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(e),
            };
            match MF_EVENT_TYPE(unsafe { event.GetType()? } as i32) {
                METransformNeedInput => self.pending_input += 1,
                METransformHaveOutput => self.process_output(out)?,
                _ => {}
            }
        }
    }

    /// Converts the captured frame and submits it. Returns false (frame dropped) when the
    /// encoder is not ready for more input.
    pub fn encode(&mut self, source: &Mutex<Latest>, pts: i64, duration: i64) -> Result<bool> {
        if self.pending_input == 0 {
            return Ok(false);
        }
        unsafe {
            // The replay buffer can only evict at keyframes; don't rely on the encoder honouring the GOP size.
            if pts - self.last_key > KEY_INTERVAL
                && let Some(codec) = &self.codec
            {
                let _ = set_u32(codec, &CODECAPI_AVEncVideoForceKeyFrame, 1);
                self.last_key = pts;
            }
            if (self.submitted - self.received) as usize + 2 > self.slots.len() && self.slots.len() < MAX_SLOTS {
                self.add_slot()?;
            }
            let texture = {
                // Held only for the GPU conversion: the capture thread waits for nothing else. The
                // conversion is queued on the same immediate context as the capture's next copy,
                // so it reads this frame even after the lock is released.
                let source = source.lock().unwrap();
                if self.input.as_ref().is_none_or(|(g, _)| *g != source.generation) {
                    self.bind_source(&source)?;
                }
                let (texture, view) = &self.slots[self.next_slot];
                let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    pInputSurface: ManuallyDrop::new(self.input.as_ref().map(|(_, v)| v.clone())),
                    ..Default::default()
                };
                let streams = [stream];
                let blt = self.video_context.VideoProcessorBlt(&self.processor, view, 0, &streams);
                let [mut stream] = streams;
                ManuallyDrop::drop(&mut stream.pInputSurface);
                blt?;
                texture.clone()
            };
            self.next_slot = (self.next_slot + 1) % self.slots.len();

            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &texture, 0, false)?;
            if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
                buffer.SetCurrentLength(b2.GetContiguousLength()?)?;
            }
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(duration)?;
            self.transform.ProcessInput(0, &sample, 0)?;
        }
        self.submitted += 1;
        self.pending_input -= 1;
        Ok(true)
    }

    /// Adds an NV12 surface where the next frame goes, so the surfaces still in use are written last.
    unsafe fn add_slot(&mut self) -> Result<()> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: self.cfg.width,
                Height: self.cfg.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut tex = None;
            self.video_device.cast::<ID3D11Device>()?.CreateTexture2D(&desc, None, Some(&mut tex))?;
            let tex = tex.unwrap();
            let mut view = None;
            self.video_device.CreateVideoProcessorOutputView(&tex, &self.enumerator, &view_desc, Some(&mut view))?;
            self.slots.insert(self.next_slot, (tex, view.unwrap()));
        }
        Ok(())
    }

    /// Points the video processor at a (new) source texture and letterboxes it
    /// into the fixed output size, preserving aspect ratio.
    unsafe fn bind_source(&mut self, source: &Latest) -> Result<()> {
        unsafe {
            let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
            };
            let mut view = None;
            self.video_device.CreateVideoProcessorInputView(&source.texture, &self.enumerator, &desc, Some(&mut view))?;
            self.input = Some((source.generation, view.unwrap()));

            let (sw, sh, ow, oh) = (source.width as f64, source.height as f64, self.cfg.width as f64, self.cfg.height as f64);
            let scale = (ow / sw).min(oh / sh);
            let (dw, dh) = ((sw * scale) as i32, (sh * scale) as i32);
            let (x, y) = ((self.cfg.width as i32 - dw) / 2, (self.cfg.height as i32 - dh) / 2);
            let src = RECT { left: 0, top: 0, right: source.width as i32, bottom: source.height as i32 };
            self.video_context.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&src));
            self.video_context.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&RECT { left: x, top: y, right: x + dw, bottom: y + dh }));
        }
        Ok(())
    }

    fn read_stream_info(&mut self) -> Result<()> {
        let info = unsafe { self.transform.GetOutputStreamInfo(0)? };
        let flags = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        self.provides_samples = info.dwFlags & flags != 0;
        self.output_size = info.cbSize.max(1 << 20);
        Ok(())
    }

    fn process_output(&mut self, out: &mut Vec<Packet>) -> Result<()> {
        unsafe {
            let sample = if self.provides_samples {
                None
            } else {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                Some(s)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(sample), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
            let mut status = 0;
            let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
            let sample = ManuallyDrop::take(&mut buffers[0].pSample);
            ManuallyDrop::drop(&mut buffers[0].pEvents);
            match result {
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let t = self.transform.GetOutputAvailableType(0, 0)?;
                    self.transform.SetOutputType(0, &t, 0)?;
                    return self.read_stream_info();
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                r => r?,
            }
            let Some(sample) = sample else { return Ok(()) };
            let data = sample_bytes(&sample)?;
            if self.sequence_header.is_none() {
                self.sequence_header = self.transform.GetOutputCurrentType(0).ok().and_then(|t| blob(&t, &MF_MT_MPEG_SEQUENCE_HEADER));
            }
            // The bitstream is authoritative, regardless of MFT sample attributes.
            let keyframe = crate::mux::is_keyframe(self.cfg.codec, &data);
            if keyframe {
                self.last_key = self.last_key.max(sample.GetSampleTime()?);
            }
            out.push(Packet { pts: sample.GetSampleTime()?, keyframe, data: data.into() });
            self.received += 1;
        }
        Ok(())
    }
}

impl Drop for HwEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(s) = self.transform.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
        }
    }
}

/// Copies an MF sample's payload into a byte vector.
pub(crate) unsafe fn sample_bytes(sample: &IMFSample) -> Result<Vec<u8>> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut ptr = null_mut();
        let mut len = 0;
        buffer.Lock(&mut ptr, None, Some(&mut len))?;
        let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
        buffer.Unlock()?;
        Ok(data)
    }
}

unsafe fn blob(attrs: &IMFAttributes, key: &windows::core::GUID) -> Option<Vec<u8>> {
    unsafe {
        let size = attrs.GetBlobSize(key).ok()?;
        let mut buf = vec![0u8; size as usize];
        attrs.GetBlob(key, &mut buf, None).ok()?;
        Some(buf)
    }
}

/// Enumerates hardware encoders for the codec on our adapter and returns the first one
/// that accepts the configuration, trying the preferred one first.
unsafe fn open_encoder(luid: LUID, manager: &IMFDXGIDeviceManager, cfg: &EncoderConfig) -> Result<(String, IMFTransform)> {
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs: IMFAttributes = attrs.unwrap();
        let luid_bytes = std::slice::from_raw_parts(&luid as *const LUID as *const u8, size_of::<LUID>());
        attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, luid_bytes)?;

        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
        let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: codec_type(cfg.codec).0 };
        let mut list: *mut Option<IMFActivate> = null_mut();
        let mut count = 0;
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &attrs,
            &mut list,
            &mut count,
        )?;
        let mut candidates: Vec<(String, IMFActivate)> =
            (0..count as usize).filter_map(|i| (*list.add(i)).take()).map(|a| (friendly_name(&a), a)).collect();
        CoTaskMemFree(Some(list as _));
        let want = cfg.preferred.to_lowercase();
        if want != "auto" {
            candidates.sort_by_key(|(name, _)| !name.to_lowercase().contains(&want));
        }

        let mut last_err = windows::core::Error::new(MF_E_TOPO_CODEC_NOT_FOUND, format!("no hardware {} encoder found for this GPU", cfg.codec.label()));
        for (name, activate) in candidates {
            match activate.ActivateObject::<IMFTransform>().and_then(|t| configure(&t, manager, cfg).map(|_| t)) {
                Ok(t) => return Ok((name, t)),
                Err(e) => {
                    let _ = activate.ShutdownObject();
                    last_err = windows::core::Error::new(e.code(), format!("encoder '{name}' rejected the configuration: {}", e.message()));
                }
            }
        }
        Err(last_err)
    }
}

/// Names of the installed hardware H.264 encoders, on any GPU (for the settings screen).
pub fn list_encoders() -> Vec<String> {
    unsafe {
        let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
        let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
        let mut list: *mut Option<IMFActivate> = null_mut();
        let mut count = 0;
        if MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, Some(&input), Some(&output), &mut list, &mut count).is_err() {
            return Vec::new();
        }
        let mut names: Vec<String> = (0..count as usize).filter_map(|i| (*list.add(i)).take()).map(|a| friendly_name(&a)).collect();
        CoTaskMemFree(Some(list as _));
        names.dedup();
        names
    }
}

unsafe fn friendly_name(activate: &IMFActivate) -> String {
    unsafe {
        let mut s = PWSTR::null();
        let mut len = 0;
        if activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut s, &mut len).is_err() {
            return "unknown encoder".into();
        }
        let name = s.to_string().unwrap_or_default();
        CoTaskMemFree(Some(s.0 as _));
        name
    }
}

unsafe fn set_u32(codec: &ICodecAPI, key: &windows::core::GUID, v: u32) -> Result<()> {
    unsafe {
        let mut var = VARIANT::default();
        (*var.Anonymous.Anonymous).vt = VT_UI4;
        (*var.Anonymous.Anonymous).Anonymous.ulVal = v;
        codec.SetValue(key, &var)
    }
}

unsafe fn configure(t: &IMFTransform, manager: &IMFDXGIDeviceManager, cfg: &EncoderConfig) -> Result<()> {
    unsafe {
        // Hardware encoders are async MFTs and must be explicitly unlocked.
        t.GetAttributes()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        t.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

        if let Ok(codec) = t.cast::<ICodecAPI>() {
            // Optional knobs: an encoder that rejects one still produces a valid stream.
            let set = |key: &windows::core::GUID, v: u32| {
                let _ = set_u32(&codec, key, v);
            };
            set(&CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32);
            set(&CODECAPI_AVEncCommonMeanBitRate, cfg.bitrate);
            // 1 s GOP: a saved clip can always start within a second of the requested point.
            set(&CODECAPI_AVEncMPVGOPSize, cfg.fps);
            // No B-frames: PTS == DTS, which keeps muxing and trimming copy-only.
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            set(&CODECAPI_AVLowLatencyMode, 1);
        }

        let video_type = |subtype: &windows::core::GUID| -> Result<IMFMediaType> {
            let mt = MFCreateMediaType()?;
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt.SetGUID(&MF_MT_SUBTYPE, subtype)?;
            mt.SetUINT64(&MF_MT_FRAME_SIZE, ((cfg.width as u64) << 32) | cfg.height as u64)?;
            mt.SetUINT64(&MF_MT_FRAME_RATE, ((cfg.fps as u64) << 32) | 1)?;
            mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
            mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            Ok(mt)
        };
        // Encoders require the output type before the input type.
        let (subtype, profile) = codec_type(cfg.codec);
        let out = video_type(&subtype)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate)?;
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
        t.SetOutputType(0, &out, 0)?;
        t.SetInputType(0, &video_type(&MFVideoFormat_NV12)?, 0)?;
        Ok(())
    }
}

type Processor = (ID3D11VideoDevice, ID3D11VideoContext, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor);

/// Sets up the GPU BGRA -> NV12 (BT.709 limited range) conversion and scaling.
unsafe fn create_processor(gpu: &Gpu, cfg: &EncoderConfig) -> Result<Processor> {
    unsafe {
        let video_device: ID3D11VideoDevice = gpu.device.cast()?;
        let video_context: ID3D11VideoContext = gpu.context.cast()?;
        let rate = DXGI_RATIONAL { Numerator: cfg.fps, Denominator: 1 };
        // Input size is a hint; sources of any size are bound later via bind_source.
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: cfg.width,
            InputHeight: cfg.height,
            OutputFrameRate: rate,
            OutputWidth: cfg.width,
            OutputHeight: cfg.height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = video_device.CreateVideoProcessorEnumerator(&content)?;
        let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;

        // Color spaces: input full-range RGB, output BT.709 limited-range YCbCr.
        // Bitfield layout: Usage:1, RGB_Range:1, YCbCr_Matrix:1, YCbCr_xvYCC:1, Nominal_Range:2.
        video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 });
        video_context.VideoProcessorSetOutputColorSpace(&processor, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) });
        video_context.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
        Ok((video_device, video_context, enumerator, processor))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{capture::create_texture, diag::ProcessMonitor};

    /// Private memory at each pipeline stage, without capturing anything (a blank texture is encoded).
    #[test]
    #[ignore]
    fn memory_by_stage() {
        unsafe {
            windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED).ok().unwrap();
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        }
        let mut mon = ProcessMonitor::new();
        let mut last = mon.sample().private_mb;
        let mut stage = |name: &str| {
            let now = mon.sample().private_mb;
            println!("{name:<28} {now:7.1} MB private ({:+.1})", now - last);
            last = now;
        };
        stage("start (COM + MF)");
        let gpu = Gpu::new().unwrap();
        stage("D3D11 device");
        let (w, h) = (1920, 1200);
        let latest = std::sync::Mutex::new(Latest { texture: create_texture(&gpu.device, w, h).unwrap(), width: w, height: h, generation: 0 });
        stage("1 BGRA frame texture");
        let cfg = EncoderConfig { width: w, height: h, fps: 60, bitrate: 20_000_000, preferred: "auto".into(), codec: Codec::H264 };
        let parts = unsafe { create_processor(&gpu, &cfg).unwrap() };
        stage("video processor");
        drop(parts);
        stage("  (processor dropped)");
        unsafe {
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager).unwrap();
            let manager: IMFDXGIDeviceManager = manager.unwrap();
            manager.ResetDevice(&gpu.device, token).unwrap();
            let luid = gpu.device.cast::<IDXGIDevice>().unwrap().GetAdapter().unwrap().GetDesc().unwrap().AdapterLuid;
            let t = open_encoder(luid, &manager, &cfg).unwrap();
            stage("encoder MFT alone");
            drop(t);
            stage("  (MFT dropped)");
        }
        let mut enc = HwEncoder::new(&gpu, cfg).unwrap();
        stage(&format!("encoder ({})", enc.name.chars().take(14).collect::<String>()));
        let (mut out, mut bytes, mut submitted, mut received, mut in_flight) = (Vec::new(), 0, 0, 0, 0);
        for n in 0..300i64 {
            enc.poll(&mut out).unwrap();
            received += out.len();
            bytes += out.drain(..).map(|p| p.data.len()).sum::<usize>();
            submitted += enc.encode(&latest, n * 166_667, 166_667).unwrap() as usize;
            in_flight = in_flight.max(submitted - received);
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        stage("after 300 frames encoded");
        println!("{submitted} submitted, {received} out, at most {in_flight} inputs in flight, {} surfaces", enc.slots.len());
        assert!(bytes > 0, "no output");
        assert!(enc.slots.len() >= (in_flight + 2).min(MAX_SLOTS), "a surface may be reused while the encoder still has it");
        drop(enc);
        stage("encoder dropped");
    }

    /// Records 3 s with every codec this PC offers and writes each to an MP4 in the temp folder.
    #[test]
    #[ignore = "needs a GPU with hardware encoders"]
    fn records_each_available_codec() {
        unsafe {
            windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED).ok().unwrap();
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        }
        let gpu = Gpu::new().unwrap();
        let (w, h) = (1280, 720);
        let latest = std::sync::Mutex::new(Latest { texture: create_texture(&gpu.device, w, h).unwrap(), width: w, height: h, generation: 0 });
        for codec in available_codecs() {
            let cfg = EncoderConfig { width: w, height: h, fps: 60, bitrate: 10_000_000, preferred: "auto".into(), codec };
            let mut enc = HwEncoder::new(&gpu, cfg).unwrap();
            let mut video = Vec::new();
            for n in 0..180i64 {
                enc.poll(&mut video).unwrap();
                enc.encode(&latest, n * 166_667, 166_667).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(16));
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            enc.poll(&mut video).unwrap();
            let keys = video.iter().filter(|p| p.keyframe).count();
            let path = std::env::temp_dir().join(format!("clipzero_codec_{codec:?}.mp4"));
            let clip = crate::mux::Clip { codec, entry: None, width: w, height: h, fps: 60, sequence_header: enc.sequence_header.clone(), video, audio: vec![] };
            let secs = crate::mux::write_mp4(&path, &clip).unwrap();
            println!("{codec:?} via {}: {} packets, {keys} keyframes, {secs:.2} s -> {}", enc.name, clip.video.len(), path.display());
            assert!(keys >= 2, "a keyframe at least every 2 s");
        }
    }
}
