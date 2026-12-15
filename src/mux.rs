//! Writes encoded packets (H.264, HEVC or AV1 video + AAC audio tracks) into an MP4 without re-encoding.
//!
//! The mp4 crate only writes H.264 sample entries, so HEVC and AV1 tracks are written with a
//! placeholder `avc1` entry that is swapped for the real `hvc1`/`av01` entry once the file is done.

use std::{
    fs::File,
    io::{BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::Arc,
};

use mp4::{
    AacConfig, AudioObjectType, AvcConfig, ChannelConfig, FourCC, MediaConfig, Mp4Config, Mp4Sample, Mp4Writer, SampleFreqIndex,
    TrackConfig, TrackType,
};

/// The video formats ClipZero records.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    #[default]
    H264,
    Hevc,
    Av1,
}

impl Codec {
    pub const ALL: [Codec; 3] = [Codec::H264, Codec::Hevc, Codec::Av1];

    pub fn label(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC (H.265)",
            Codec::Av1 => "AV1",
        }
    }

    /// The bitrate to record at for a bitrate setting chosen in H.264 terms: HEVC and AV1 look
    /// about the same at 60% of it, so their clips come out smaller instead of only sharper.
    pub fn bitrate(self, h264: u32) -> u32 {
        if self == Codec::H264 { h264 } else { (h264 as u64 * 3 / 5) as u32 }
    }
}

/// One encoded frame: an Annex-B H.264/HEVC access unit, an AV1 temporal unit (OBUs) or one raw AAC frame.
#[derive(Clone)]
pub struct Packet {
    /// Presentation time in 100 ns units, relative to the recording session start.
    pub pts: i64,
    pub keyframe: bool,
    /// Shared so snapshotting the replay buffer never copies bitstream data.
    pub data: Arc<[u8]>,
}

/// Everything needed to write a clip.
pub struct Clip {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Parameter sets from the encoder (Annex-B SPS/PPS(/VPS), or AV1 sequence header OBUs),
    /// used if keyframes don't carry them in-band.
    pub sequence_header: Option<Vec<u8>>,
    /// A finished video sample entry to use as is (trimming copies the source clip's).
    pub entry: Option<Vec<u8>>,
    pub video: Vec<Packet>,
    /// One entry per audio track; each packet is a raw AAC-LC frame (48 kHz stereo, 1024 samples).
    pub audio: Vec<Vec<Packet>>,
}

pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_BITRATE: u32 = 192_000;
const AAC_FRAME: u32 = 1024;
const VIDEO_TIMESCALE: u32 = 90_000;

/// Iterates the NAL units of an Annex-B stream (without start codes).
pub fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends: Vec<usize> = starts
        .iter()
        .skip(1)
        .map(|&s| {
            // Trim the start code (and a 4-byte code's extra zero) before the next NAL.
            let mut e = s - 3;
            while e > 0 && data[e - 1] == 0 {
                e -= 1;
            }
            e
        })
        .chain(std::iter::once(data.len()))
        .collect();
    starts.into_iter().zip(ends).map(move |(s, e)| &data[s..e.max(s)])
}

/// Converts an Annex-B access unit into length-prefixed (AVCC) form, dropping
/// SPS/PPS/AUD NAL units because those live in the `avcC` box.
pub fn annexb_to_avcc(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    for nal in nal_units(data) {
        if nal.is_empty() || matches!(nal[0] & 0x1f, 7..=9) {
            continue;
        }
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    out
}

fn hevc_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0xff, |b| (b >> 1) & 0x3f)
}

/// True if the access unit starts a new GOP (a decoder can start there).
pub fn is_keyframe(codec: Codec, data: &[u8]) -> bool {
    match codec {
        Codec::H264 => nal_units(data).any(|n| n.first().map(|b| b & 0x1f) == Some(5)),
        // IRAP pictures: BLA, IDR and CRA (CRA has no leading pictures without B-frames).
        Codec::Hevc => nal_units(data).any(|n| (16..=21).contains(&hevc_type(n))),
        // The first frame header: show_existing_frame = 0 and frame_type = KEY_FRAME.
        Codec::Av1 => obus(data).into_iter().find(|o| o.0 == 3 || o.0 == 6).and_then(|o| o.2.first().copied()).is_some_and(|b| b & 0xe0 == 0),
    }
}

/// An access unit as stored in the MP4: length-prefixed NAL units without parameter sets or
/// delimiters (those live in the sample entry), or AV1 OBUs without temporal delimiters.
fn to_sample(codec: Codec, data: &[u8]) -> Vec<u8> {
    match codec {
        Codec::H264 => annexb_to_avcc(data),
        Codec::Hevc => {
            let mut out = Vec::with_capacity(data.len() + 16);
            for nal in nal_units(data).filter(|n| !n.is_empty() && !(32..=35).contains(&hevc_type(n))) {
                out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                out.extend_from_slice(nal);
            }
            out
        }
        // Temporal delimiter (2) and padding (15) OBUs are not stored in MP4.
        Codec::Av1 => obus(data).into_iter().filter(|o| o.0 != 2 && o.0 != 15).flat_map(|o| o.1.iter().copied()).collect(),
    }
}

/// The OBUs of AV1 low-overhead data as (type, whole OBU, payload). Stops at malformed data.
fn obus(mut data: &[u8]) -> Vec<(u8, &[u8], &[u8])> {
    let mut out = Vec::new();
    while let Some(&h) = data.first() {
        let mut i = 1 + ((h >> 2) & 1) as usize; // optional extension byte
        let len = if h & 2 != 0 {
            let Some((len, used)) = data.get(i..).and_then(leb128) else { break };
            i += used;
            len
        } else {
            data.len().saturating_sub(i) // no size field: the OBU runs to the end
        };
        let Some(payload) = data.get(i..i + len) else { break };
        out.push(((h >> 3) & 0xf, &data[..i + len], payload));
        data = &data[i + len..];
    }
    out
}

fn leb128(d: &[u8]) -> Option<(usize, usize)> {
    let mut v = 0usize;
    for (i, b) in d.iter().take(8).enumerate() {
        v |= ((b & 0x7f) as usize) << (7 * i);
        if b & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

/// Finds the first SPS and PPS in Annex-B data.
pub fn find_sps_pps(data: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut sps = None;
    let mut pps = None;
    for nal in nal_units(data) {
        match nal.first().map(|b| b & 0x1f) {
            Some(7) if sps.is_none() => sps = Some(nal.to_vec()),
            Some(8) if pps.is_none() => pps = Some(nal.to_vec()),
            _ => {}
        }
    }
    Some((sps?, pps?))
}

/// Removes emulation prevention bytes (00 00 03 → 00 00) from a NAL unit.
fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    for &b in nal {
        if b == 3 && out.ends_with(&[0, 0]) {
            continue;
        }
        out.push(b);
    }
    out
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn read(&mut self, n: u32) -> Option<u64> {
        let mut v = 0;
        for _ in 0..n {
            let byte = *self.data.get(self.pos / 8)?;
            v = (v << 1) | ((byte >> (7 - self.pos % 8)) & 1) as u64;
            self.pos += 1;
        }
        Some(v)
    }
    fn skip_uvlc(&mut self) -> Option<()> {
        let mut zeros = 0;
        while self.read(1)? == 0 {
            zeros += 1;
            if zeros >= 32 {
                return Some(());
            }
        }
        self.read(zeros).map(|_| ())
    }
}

/// (seq_profile, seq_level_idx[0], seq_tier[0]) from an AV1 sequence header OBU payload.
fn av1_seq_info(payload: &[u8]) -> Option<(u8, u8, u8)> {
    let mut r = Bits { data: payload, pos: 0 };
    let profile = r.read(3)? as u8;
    r.read(1)?; // still_picture
    if r.read(1)? == 1 {
        return Some((profile, r.read(5)? as u8, 0)); // reduced_still_picture_header
    }
    if r.read(1)? == 1 {
        // timing_info
        r.read(64)?;
        if r.read(1)? == 1 {
            r.skip_uvlc()?;
        }
        if r.read(1)? == 1 {
            // decoder_model_info
            r.read(5 + 32 + 5 + 5)?;
        }
    }
    r.read(1 + 5 + 12)?; // initial_display_delay_present, operating_points_cnt_minus_1, operating_point_idc[0]
    let level = r.read(5)? as u8;
    let tier = if level > 7 { r.read(1)? as u8 } else { 0 };
    Some((profile, level, tier))
}

fn mp4_box(name: &[u8; 4], body: &[u8]) -> Vec<u8> {
    [&(body.len() as u32 + 8).to_be_bytes()[..], name, body].concat()
}

/// A VisualSampleEntry (ISO 14496-12) holding one codec configuration box.
fn visual_entry(name: &[u8; 4], width: u32, height: u32, config: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 6]; // reserved
    b.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    b.extend_from_slice(&[0; 16]); // pre_defined, reserved
    b.extend_from_slice(&(width as u16).to_be_bytes());
    b.extend_from_slice(&(height as u16).to_be_bytes());
    b.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi
    b.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    b.extend_from_slice(&[0; 4]); // reserved
    b.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    b.extend_from_slice(&[0; 32]); // compressorname
    b.extend_from_slice(&[0x00, 0x18, 0xff, 0xff]); // depth 24, pre_defined -1
    b.extend_from_slice(config);
    mp4_box(name, &b)
}

/// `hvcC` from Annex-B VPS, SPS and PPS. The chroma format and bit depth are fixed:
/// ClipZero always encodes 8-bit 4:2:0 (NV12).
fn hvcc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    let rbsp = unescape(&sps[..sps.len().min(64)]);
    // After the 2-byte NAL header and one byte of ids: general profile_tier_level, 12 bytes,
    // laid out exactly as hvcC stores it.
    let ptl = rbsp.get(3..15)?;
    let (layers, nested) = (((rbsp[2] >> 1) & 7) + 1, rbsp[2] & 1);
    let mut c = vec![1];
    c.extend_from_slice(ptl);
    c.extend_from_slice(&[0xf0, 0x00, 0xfc, 0xfd, 0xf8, 0xf8, 0, 0]);
    c.push((layers << 3) | (nested << 2) | 3); // 4-byte NAL lengths
    c.push(3);
    for (ty, nal) in [(32u8, vps), (33, sps), (34, pps)] {
        c.push(0x80 | ty);
        c.extend_from_slice(&1u16.to_be_bytes());
        c.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        c.extend_from_slice(nal);
    }
    Some(mp4_box(b"hvcC", &c))
}

/// `av1C` from a sequence header OBU (8-bit 4:2:0, as for hvcC).
fn av1c(obu: &[u8], payload: &[u8]) -> Option<Vec<u8>> {
    let (profile, level, tier) = av1_seq_info(payload)?;
    Some(mp4_box(b"av1C", &[&[0x81, (profile << 5) | level, (tier << 7) | 0x0c, 0][..], obu].concat()))
}

/// The `hvc1`/`av01` sample entry for a clip, from its first keyframe or the encoder's header.
fn build_entry(clip: &Clip, key: &[u8]) -> Result<Vec<u8>, Error> {
    let header = clip.sequence_header.as_deref().unwrap_or_default();
    match clip.codec {
        Codec::H264 => Err("H.264 uses the mp4 crate's entry".into()),
        Codec::Hevc => {
            let find = |ty: u8| nal_units(key).chain(nal_units(header)).find(|n| hevc_type(n) == ty);
            let (vps, sps, pps) = (find(32).ok_or("no HEVC VPS")?, find(33).ok_or("no HEVC SPS")?, find(34).ok_or("no HEVC PPS")?);
            Ok(visual_entry(b"hvc1", clip.width, clip.height, &hvcc(vps, sps, pps).ok_or("unreadable HEVC SPS")?))
        }
        Codec::Av1 => {
            // The encoder's header may itself be an av1C record (marker 0x81) followed by OBUs.
            let header = if header.first() == Some(&0x81) { header.get(4..).unwrap_or_default() } else { header };
            let all = [obus(key), obus(header)].concat();
            let seq = all.into_iter().find(|o| o.0 == 1).ok_or("no AV1 sequence header")?;
            Ok(visual_entry(b"av01", clip.width, clip.height, &av1c(seq.1, seq.2).ok_or("unreadable AV1 sequence header")?))
        }
    }
}

/// A box's (size, name) at `buf[at..]`. 64-bit sizes are not used inside `moov`.
fn box_at(buf: &[u8], at: usize) -> Option<(usize, &[u8])> {
    let size = u32::from_be_bytes(buf.get(at..at + 4)?.try_into().ok()?) as usize;
    (size >= 8 && at + size <= buf.len()).then(|| (size, &buf[at + 4..at + 8]))
}

/// The first child box named `name` inside the box at `parent` (`skip`: bytes before the children).
fn child(buf: &[u8], parent: usize, skip: usize, name: &[u8]) -> Option<usize> {
    let (size, _) = box_at(buf, parent)?;
    let mut at = parent + 8 + skip;
    while at < parent + size {
        let (s, n) = box_at(buf, at)?;
        if n == name {
            return Some(at);
        }
        at += s;
    }
    None
}

/// In a `moov` box: the offsets of the boxes enclosing the first video sample entry
/// (moov, trak, mdia, minf, stbl, stsd) and the entry's own offset.
fn find_video_entry(moov: &[u8]) -> Option<(Vec<usize>, usize)> {
    let (size, _) = box_at(moov, 0)?;
    let mut at = 8;
    while at < size {
        let (s, name) = box_at(moov, at)?;
        if name == b"trak" {
            let mdia = child(moov, at, 0, b"mdia")?;
            let minf = child(moov, mdia, 0, b"minf")?;
            let stbl = child(moov, minf, 0, b"stbl")?;
            let stsd = child(moov, stbl, 0, b"stsd")?;
            let entry = stsd + 16; // version/flags and entry_count come first
            if box_at(moov, entry).is_some_and(|(_, n)| [b"avc1", b"hvc1", b"hev1", b"av01"].iter().any(|v| v[..] == *n)) {
                return Some((vec![0, at, mdia, minf, stbl, stsd], entry));
            }
        }
        at += s;
    }
    None
}

/// The `moov` box of an MP4 file and its offset.
fn read_moov(file: &mut File) -> std::io::Result<(u64, Vec<u8>)> {
    let len = file.seek(SeekFrom::End(0))?;
    let mut at = 0;
    while at + 8 <= len {
        file.seek(SeekFrom::Start(at))?;
        let mut h = [0u8; 16];
        file.read_exact(&mut h[..8])?;
        let mut size = u32::from_be_bytes(h[..4].try_into().unwrap()) as u64;
        if size == 1 {
            file.read_exact(&mut h[8..])?;
            size = u64::from_be_bytes(h[8..].try_into().unwrap());
        } else if size == 0 {
            size = len - at;
        }
        if size > len - at {
            break; // cut short or damaged: never allocate what the box claims
        }
        if &h[4..8] == b"moov" {
            let mut moov = vec![0; size as usize];
            file.seek(SeekFrom::Start(at))?;
            file.read_exact(&mut moov)?;
            return Ok((at, moov));
        }
        if size < 8 {
            break;
        }
        at += size;
    }
    Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "no moov box"))
}

/// The video sample entry of an MP4 (avc1, hvc1/hev1 or av01 box), for copying it into a trimmed clip.
pub fn video_entry(path: &Path) -> Option<Vec<u8>> {
    let (_, moov) = read_moov(&mut File::open(path).ok()?).ok()?;
    let (_, at) = find_video_entry(&moov)?;
    let (size, _) = box_at(&moov, at)?;
    Some(moov[at..at + size].to_vec())
}

/// The codec of a sample entry from [`video_entry`].
pub fn entry_codec(entry: &[u8]) -> Option<Codec> {
    match entry.get(4..8)? {
        b"avc1" => Some(Codec::H264),
        b"hvc1" | b"hev1" => Some(Codec::Hevc),
        b"av01" => Some(Codec::Av1),
        _ => None,
    }
}

/// Swaps the first video sample entry in the file's `moov` for `entry`. `moov` is the last box
/// the mp4 crate writes, so it can grow or shrink without moving any sample data.
fn replace_video_entry(file: &mut File, entry: &[u8]) -> Result<(), Error> {
    let (at, mut moov) = read_moov(file)?;
    let (parents, e) = find_video_entry(&moov).ok_or("no video sample entry")?;
    let (old, _) = box_at(&moov, e).ok_or("bad sample entry")?;
    moov.splice(e..e + old, entry.iter().copied());
    let delta = entry.len() as i64 - old as i64;
    for p in parents {
        let size = u32::from_be_bytes(moov[p..p + 4].try_into().unwrap()) as i64 + delta;
        moov[p..p + 4].copy_from_slice(&(size as u32).to_be_bytes());
    }
    file.seek(SeekFrom::Start(at))?;
    file.write_all(&moov)?;
    file.set_len(at + moov.len() as u64)?;
    Ok(())
}

type Error = Box<dyn std::error::Error + Send + Sync>;

/// Writes the clip to `path`, starting at its first video keyframe.
/// Returns the clip duration in seconds.
pub fn write_mp4(path: &Path, clip: &Clip) -> Result<f64, Error> {
    let first = clip.video.iter().position(|p| p.keyframe).ok_or("no keyframe recorded yet")?;
    let video = &clip.video[first..];
    let entry = match (&clip.entry, clip.codec) {
        (Some(e), _) => Some(e.clone()),
        (None, Codec::H264) => None,
        (None, _) => Some(build_entry(clip, &video[0].data)?),
    };
    // With a finished entry, the avc1 written here is only a placeholder.
    let (sps, pps) = match entry {
        Some(_) => (vec![0x67, 0x64, 0x00, 0x28], vec![0x68, 0xee, 0x3c, 0x80]),
        None => find_sps_pps(&video[0].data).or_else(|| clip.sequence_header.as_deref().and_then(find_sps_pps)).ok_or("no SPS/PPS available")?,
    };

    let config = Mp4Config {
        major_brand: str::parse("isom")?,
        minor_version: 512,
        compatible_brands: ["isom", "iso2", "avc1", "mp41"].iter().map(|b| str::parse::<FourCC>(b)).collect::<Result<_, _>>()?,
        // The mp4 crate adds each sample's duration to tkhd/mvhd in this timescale, truncating:
        // with 1000, a 60 fps frame counts as 16 ms and headers came out ~4% short. 90 kHz is exact
        // for video and for AAC frames (1024 samples at 48 kHz = 1920 ticks).
        timescale: VIDEO_TIMESCALE,
    };
    // Readable too: a finished HEVC/AV1 file gets its sample entry swapped.
    let file = File::options().read(true).write(true).create(true).truncate(true).open(path)?;
    let mut writer = Mp4Writer::write_start(BufWriter::new(file), &config)?;
    writer.add_track(&TrackConfig {
        track_type: TrackType::Video,
        timescale: VIDEO_TIMESCALE,
        language: "und".into(),
        media_conf: MediaConfig::AvcConfig(AvcConfig {
            width: clip.width as u16,
            height: clip.height as u16,
            seq_param_set: sps,
            pic_param_set: pps,
        }),
    })?;
    for _ in &clip.audio {
        writer.add_track(&TrackConfig {
            track_type: TrackType::Audio,
            timescale: AUDIO_RATE,
            language: "und".into(),
            media_conf: MediaConfig::AacConfig(AacConfig {
                bitrate: AUDIO_BITRATE,
                profile: AudioObjectType::AacLowComplexity,
                freq_index: SampleFreqIndex::Freq48000,
                chan_conf: ChannelConfig::Stereo,
            }),
        })?;
    }

    let base = video[0].pts;
    let rel = |pts: i64, scale: u32| ((pts - base).max(0) as u64) * scale as u64 / 10_000_000;
    // (time in 100 ns, track id, sample): sorted by time so tracks are interleaved on disk.
    let mut samples: Vec<(i64, u32, Mp4Sample)> = Vec::with_capacity(video.len() + clip.audio.iter().map(Vec::len).sum::<usize>());
    let nominal = VIDEO_TIMESCALE / clip.fps.max(1);
    for (i, p) in video.iter().enumerate() {
        let start = rel(p.pts, VIDEO_TIMESCALE);
        // Durations come from timestamp deltas so dropped frames keep real-time sync.
        let duration = video
            .get(i + 1)
            .map(|n| rel(n.pts, VIDEO_TIMESCALE).saturating_sub(start) as u32)
            .filter(|&d| d > 0)
            .unwrap_or(nominal);
        let sample = Mp4Sample { start_time: start, duration, rendering_offset: 0, is_sync: p.keyframe, bytes: to_sample(clip.codec, &p.data).into() };
        samples.push((p.pts, 1, sample));
    }
    let end = video.last().map_or(base, |p| p.pts);
    for (t, track) in clip.audio.iter().enumerate() {
        let mut next = 0;
        for p in track.iter().filter(|p| p.pts >= base && p.pts <= end) {
            // AAC frames are contiguous; place each at its timestamp but never overlap the previous one.
            let start = rel(p.pts, AUDIO_RATE).max(next);
            next = start + AAC_FRAME as u64;
            let sample = Mp4Sample { start_time: start, duration: AAC_FRAME, rendering_offset: 0, is_sync: true, bytes: p.data.to_vec().into() };
            samples.push((p.pts, t as u32 + 2, sample));
        }
    }
    samples.sort_by_key(|(pts, _, _)| *pts);
    for (_, track, sample) in &samples {
        writer.write_sample(*track, sample)?;
    }
    writer.write_end()?;
    if let Some(entry) = entry {
        let mut file = writer.into_writer().into_inner().map_err(|e| e.into_error())?;
        replace_video_entry(&mut file, &entry)?;
    }
    Ok((end - base) as f64 / 1e7 + 1.0 / clip.fps.max(1) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: [u8; 4] = [0x67, 0x64, 0x00, 0x28];
    const PPS: [u8; 3] = [0x68, 0xee, 0x3c];

    fn annexb(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter().flat_map(|n| [&[0, 0, 0, 1][..], n].concat()).collect()
    }

    pub fn packet(pts: i64, keyframe: bool, data: &[u8]) -> Packet {
        Packet { pts, keyframe, data: data.into() }
    }

    #[test]
    fn splits_and_converts_nals() {
        let idr = [0x65, 0x88, 0x00, 0x00, 0x00, 0x12];
        let au = annexb(&[&[0x09, 0xf0], &SPS, &PPS, &idr]);
        let nals: Vec<_> = nal_units(&au).collect();
        assert_eq!(nals, vec![&[0x09, 0xf0][..], &SPS, &PPS, &idr]);
        assert_eq!(find_sps_pps(&au), Some((SPS.to_vec(), PPS.to_vec())));
        assert_eq!(annexb_to_avcc(&au), [&[0, 0, 0, 6][..], &idr].concat());
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// Writes `video` as an MP4, trims it, and returns the written and the trimmed sample entries.
    fn entries(codec: Codec, video: Vec<Packet>) -> (Vec<u8>, Vec<u8>) {
        let dir = std::env::temp_dir().join(format!("clipzero_codec_test_{codec:?}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (src, dst) = (dir.join("clip.mp4"), dir.join("trimmed.mp4"));
        write_mp4(&src, &Clip { codec, entry: None, width: 640, height: 360, fps: 30, sequence_header: None, video, audio: vec![] }).unwrap();
        crate::trim::trim(&src, &dst, 1.2, 3.0, &[]).unwrap();
        let out = (video_entry(&src).unwrap(), video_entry(&dst).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
        out
    }

    #[test]
    fn hevc_entry_keyframes_and_trim() {
        // Parameter sets from libx265 (Main, level 2.1, 640x360).
        let vps = unhex("40010c01ffff01600000030090000003000003003f928090");
        let sps = unhex("42010101600000030090000003000003003fa0050201696592a4932bc05a020000030002000003003c10");
        let pps = unhex("4401c172b46240");
        let key = annexb(&[&[0x46, 0x01, 0x10], &vps, &sps, &pps, &[0x26, 0x01, 0xaf]]); // AUD, VPS, SPS, PPS, IDR
        let delta = annexb(&[&[0x46, 0x01, 0x50], &[0x02, 0x01, 0xd0]]); // AUD, TRAIL_R
        assert!(is_keyframe(Codec::Hevc, &key) && !is_keyframe(Codec::Hevc, &delta));
        assert_eq!(to_sample(Codec::Hevc, &key), [&[0, 0, 0, 3][..], &[0x26, 0x01, 0xaf]].concat(), "only the picture is stored");
        let video = (0..120).map(|i| packet(i * 10_000_000 / 30, i % 30 == 0, if i % 30 == 0 { &key } else { &delta })).collect();
        let (entry, trimmed) = entries(Codec::Hevc, video);
        assert_eq!(&entry[4..8], b"hvc1");
        assert_eq!(&entry[90..94], b"hvcC");
        // configurationVersion, then profile_tier_level as in the SPS: Main, progressive, level 63.
        assert_eq!(&entry[94..107], &[1, 0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 0x3f]);
        assert!(entry.windows(sps.len()).any(|w| w == sps.as_slice()), "the SPS is in the hvcC");
        assert_eq!(trimmed, entry, "trimming copies the sample entry");
    }

    #[test]
    fn av1_entry_keyframes_and_trim() {
        // Sequence header OBU from SVT-AV1 (Main, level 2.1).
        let seq = unhex("0a0b0000000cc4ff671abe6010");
        let td = [0x12, 0x00];
        let key = [&td[..], &seq, &[0x32, 0x02, 0x10, 0x00]].concat(); // TD, sequence header, KEY_FRAME frame
        let delta = [&td[..], &[0x32, 0x02, 0x30, 0x00]].concat(); // TD, INTER_FRAME frame
        assert!(is_keyframe(Codec::Av1, &key) && !is_keyframe(Codec::Av1, &delta));
        assert_eq!(to_sample(Codec::Av1, &delta), [0x32, 0x02, 0x30, 0x00], "temporal delimiters are dropped");
        let video = (0..120).map(|i| packet(i * 10_000_000 / 30, i % 30 == 0, if i % 30 == 0 { &key } else { &delta })).collect();
        let (entry, trimmed) = entries(Codec::Av1, video);
        assert_eq!(&entry[4..8], b"av01");
        assert_eq!(&entry[90..94], b"av1C");
        assert_eq!(&entry[94..98], &[0x81, 0x01, 0x0c, 0]); // profile 0 level 1, tier 0, 8-bit 4:2:0
        assert_eq!(&entry[98..], seq.as_slice());
        assert_eq!(trimmed, entry);
    }

    #[test]
    fn mp4_roundtrip_with_audio_tracks() {
        let key = annexb(&[&SPS, &PPS, &[0x65, 1, 2, 3]]);
        let delta = annexb(&[&[0x41, 4, 5]]);
        let video: Vec<Packet> = (0..10).map(|i| packet(i * 166_667, i % 5 == 1, if i % 5 == 1 { &key } else { &delta })).collect();
        // ~21.3 ms AAC frames covering the same span, starting before the first keyframe.
        let audio: Vec<Packet> = (0..80).map(|i| packet(i * 213_333, true, &[0x21, 0x10, 0x04])).collect();
        let clip = Clip { width: 64, height: 64, fps: 60, sequence_header: None, entry: None, codec: Codec::H264, video, audio: vec![audio.clone(), audio] };
        let path = std::env::temp_dir().join("clipzero_mux_test.mp4");
        let secs = write_mp4(&path, &clip).unwrap();
        assert!((secs - 9.0 / 60.0).abs() < 0.01, "{secs}");

        let f = File::open(&path).unwrap();
        let size = f.metadata().unwrap().len();
        let mut r = mp4::Mp4Reader::read_header(std::io::BufReader::new(f), size).unwrap();
        assert_eq!(r.tracks().len(), 3);
        let v = r.tracks().get(&1).unwrap();
        assert_eq!((v.width(), v.height(), v.sample_count()), (64, 64, 9));
        // Audio is trimmed to the video span: frames 1..=7 (pts 213_333..=1_493_331 within 166_667..=1_500_003).
        assert_eq!(r.tracks().get(&2).unwrap().sample_count(), 7);
        assert!(r.read_sample(1, 1).unwrap().unwrap().is_sync);
        assert!(!r.read_sample(1, 2).unwrap().unwrap().is_sync);
        std::fs::remove_file(path).ok();
    }
}
