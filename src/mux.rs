//! Writes encoded packets (H.264 video + AAC audio tracks) into an MP4 without re-encoding.

use std::{fs::File, io::BufWriter, path::Path, sync::Arc};

use mp4::{
    AacConfig, AudioObjectType, AvcConfig, ChannelConfig, FourCC, MediaConfig, Mp4Config, Mp4Sample, Mp4Writer, SampleFreqIndex,
    TrackConfig, TrackType,
};

/// One encoded frame: an Annex-B H.264 access unit or one raw AAC frame.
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
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Annex-B SPS/PPS from the encoder, used if keyframes don't carry them in-band.
    pub sequence_header: Option<Vec<u8>>,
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

/// Writes the clip to `path`, starting at its first video keyframe.
/// Returns the clip duration in seconds.
pub fn write_mp4(path: &Path, clip: &Clip) -> Result<f64, Box<dyn std::error::Error + Send + Sync>> {
    let first = clip.video.iter().position(|p| p.keyframe).ok_or("no keyframe recorded yet")?;
    let video = &clip.video[first..];
    let (sps, pps) = find_sps_pps(&video[0].data)
        .or_else(|| clip.sequence_header.as_deref().and_then(find_sps_pps))
        .ok_or("no SPS/PPS available")?;

    let config = Mp4Config {
        major_brand: str::parse("isom")?,
        minor_version: 512,
        compatible_brands: ["isom", "iso2", "avc1", "mp41"].iter().map(|b| str::parse::<FourCC>(b)).collect::<Result<_, _>>()?,
        // The mp4 crate adds each sample's duration to tkhd/mvhd in this timescale, truncating:
        // with 1000, a 60 fps frame counts as 16 ms and headers came out ~4% short. 90 kHz is exact
        // for video and for AAC frames (1024 samples at 48 kHz = 1920 ticks).
        timescale: VIDEO_TIMESCALE,
    };
    let mut writer = Mp4Writer::write_start(BufWriter::new(File::create(path)?), &config)?;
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
        let sample = Mp4Sample { start_time: start, duration, rendering_offset: 0, is_sync: p.keyframe, bytes: annexb_to_avcc(&p.data).into() };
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

    #[test]
    fn mp4_roundtrip_with_audio_tracks() {
        let key = annexb(&[&SPS, &PPS, &[0x65, 1, 2, 3]]);
        let delta = annexb(&[&[0x41, 4, 5]]);
        let video: Vec<Packet> = (0..10).map(|i| packet(i * 166_667, i % 5 == 1, if i % 5 == 1 { &key } else { &delta })).collect();
        // ~21.3 ms AAC frames covering the same span, starting before the first keyframe.
        let audio: Vec<Packet> = (0..80).map(|i| packet(i * 213_333, true, &[0x21, 0x10, 0x04])).collect();
        let clip = Clip { width: 64, height: 64, fps: 60, sequence_header: None, video, audio: vec![audio.clone(), audio] };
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
