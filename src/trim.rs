//! Lossless trimming: copies the packets of a time range into a new MP4.
//!
//! The cut starts at the last keyframe at or before the requested start (ClipZero
//! records a keyframe every second), so nothing is re-encoded and quality is
//! unchanged. Works on clips in ClipZero's own format: H.264, HEVC or AV1 without
//! B-frames plus 48 kHz stereo AAC tracks. The video sample entry is copied as is.

use std::{fs::File, io::BufReader, path::Path};

use mp4::{ChannelConfig, Mp4Reader, SampleFreqIndex, TrackType};

use crate::mux::{Clip, Codec, Packet, entry_codec, video_entry, write_mp4};

type Error = Box<dyn std::error::Error + Send + Sync>;

/// AVCC (4-byte length prefixes) → Annex-B (start codes), as the muxer expects.
fn avcc_to_annexb(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut i = 0;
    while i + 4 <= data.len() {
        let n = u32::from_be_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]) as usize;
        let end = (i + 4 + n).min(data.len());
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[i + 4..end]);
        i = end;
    }
    out
}

/// Writes `[start, end)` seconds of `src` to `dst`, with the audio tracks whose `keep` entry is
/// not false. Returns the new clip's length in seconds.
pub fn trim(src: &Path, dst: &Path, start: f64, end: f64, keep: &[bool]) -> Result<f64, Error> {
    let file = File::open(src)?;
    let size = file.metadata()?.len();
    let mut mp4 = Mp4Reader::read_header(BufReader::new(file), size)?;
    let mut ids: Vec<u32> = mp4.tracks().keys().copied().collect();
    ids.sort_unstable();

    let video_id = *ids.iter().find(|id| mp4.tracks()[id].track_type().ok() == Some(TrackType::Video)).ok_or("the clip has no video track")?;
    let entry = video_entry(src).ok_or("only H.264, HEVC and AV1 clips can be trimmed")?;
    let codec = entry_codec(&entry).ok_or("only H.264, HEVC and AV1 clips can be trimmed")?;
    let (width, height, fps, timescale, count) = {
        let t = &mp4.tracks()[&video_id];
        (t.width() as u32, t.height() as u32, t.frame_rate().round().max(1.0) as u32, t.timescale() as i64, t.sample_count())
    };
    let to_100ns = |t: u64, scale: i64| (t as i128 * 10_000_000 / scale as i128) as i64;
    let (start_100ns, end_100ns) = ((start.max(0.0) * 1e7) as i64, (end * 1e7) as i64);

    let mut video = Vec::new();
    for id in 1..=count {
        let Some(s) = mp4.read_sample(video_id, id)? else { continue };
        if s.rendering_offset != 0 {
            return Err("this clip uses B-frames; only ClipZero recordings can be trimmed without re-encoding".into());
        }
        let pts = to_100ns(s.start_time, timescale);
        if pts >= end_100ns {
            break;
        }
        if s.is_sync && pts <= start_100ns {
            video.clear(); // restart at the latest keyframe before the cut
        }
        // AV1 samples are OBUs already; the muxer wants NAL units with start codes.
        let data = if codec == Codec::Av1 { s.bytes.to_vec() } else { avcc_to_annexb(&s.bytes) };
        video.push(Packet { pts, keyframe: s.is_sync, data: data.into() });
    }
    if end <= start || !video.first().is_some_and(|p| p.keyframe) || video.last().is_some_and(|p| p.pts < start_100ns) {
        return Err("the selected range contains no video".into());
    }

    let mut audio = Vec::new();
    let audio_ids: Vec<u32> = ids.iter().copied().filter(|id| mp4.tracks()[id].track_type().ok() == Some(TrackType::Audio)).collect();
    for (i, id) in audio_ids.into_iter().enumerate() {
        if !keep.get(i).copied().unwrap_or(true) {
            continue;
        }
        let (scale, n) = {
            let t = &mp4.tracks()[&id];
            if t.sample_freq_index().ok() != Some(SampleFreqIndex::Freq48000) || t.channel_config().ok() != Some(ChannelConfig::Stereo) {
                return Err("only 48 kHz stereo AAC audio can be trimmed".into());
            }
            (t.timescale() as i64, t.sample_count())
        };
        let mut track = Vec::new();
        for sid in 1..=n {
            let Some(s) = mp4.read_sample(id, sid)? else { continue };
            let pts = to_100ns(s.start_time, scale);
            if pts >= end_100ns {
                break;
            }
            // The muxer drops frames outside the video span.
            track.push(Packet { pts, keyframe: true, data: s.bytes.to_vec().into() });
        }
        audio.push(track);
    }

    let clip = Clip { codec, entry: Some(entry), width, height, fps, sequence_header: None, video, audio };
    // Written under a temporary name, so a failed trim never leaves a broken .mp4.
    let part = dst.with_extension("mp4.part");
    let secs = write_mp4(&part, &clip).inspect_err(|_| {
        let _ = std::fs::remove_file(&part);
    })?;
    std::fs::rename(&part, dst)?;
    Ok(secs)
}

/// A free "<stem> (trimmed[ n]).mp4" next to `src`.
pub fn trimmed_name(src: &Path) -> std::path::PathBuf {
    let stem = src.file_stem().unwrap_or_default().to_string_lossy();
    (1..)
        .map(|i| src.with_file_name(if i == 1 { format!("{stem} (trimmed).mp4") } else { format!("{stem} (trimmed {i}).mp4") }))
        .find(|p| !p.exists())
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_at_keyframes_and_keeps_audio_tracks() {
        let dir = std::env::temp_dir().join(format!("clipzero_trim_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("clip.mp4");
        let sps = [0x67, 0x64, 0x00, 0x28];
        let pps = [0x68, 0xee, 0x3c];
        let key: Vec<u8> = [&[0, 0, 0, 1][..], &sps, &[0, 0, 0, 1], &pps, &[0, 0, 0, 1, 0x65, 1, 2]].concat();
        // 4 s at 30 fps, keyframe every second; two AAC tracks.
        let video = (0..120).map(|i| Packet { pts: i * 10_000_000 / 30, keyframe: i % 30 == 0, data: if i % 30 == 0 { key.clone().into() } else { vec![0, 0, 0, 1, 0x41, 9].into() } }).collect();
        let track: Vec<Packet> = (0..188).map(|i| Packet { pts: i * 213_333, keyframe: true, data: vec![0x21, 0x10, 0x04].into() }).collect();
        write_mp4(&src, &Clip { codec: Codec::H264, entry: None, width: 64, height: 64, fps: 30, sequence_header: None, video, audio: vec![track.clone(), track] }).unwrap();

        let dst = trimmed_name(&src);
        assert_eq!(dst.file_name().unwrap(), "clip (trimmed).mp4");
        // 1.5..3.2 s starts at the keyframe at 1.0 s and ends before 3.2 s.
        let secs = trim(&src, &dst, 1.5, 3.2, &[]).unwrap();
        assert!((secs - 2.2).abs() < 0.05, "{secs}");
        let f = File::open(&dst).unwrap();
        let size = f.metadata().unwrap().len();
        let mut r = Mp4Reader::read_header(BufReader::new(f), size).unwrap();
        assert_eq!(r.tracks().len(), 3);
        assert!((r.duration().as_secs_f64() - secs).abs() < 0.02, "movie header duration {:?}", r.duration());
        assert_eq!(r.tracks()[&1].sample_count(), 66); // frames 30..=95
        assert!(r.read_sample(1, 1).unwrap().unwrap().is_sync);
        let audio = r.tracks()[&2].sample_count();
        assert!((100..=105).contains(&audio), "audio frames {audio}");
        assert_eq!(trimmed_name(&src).file_name().unwrap(), "clip (trimmed 2).mp4");

        assert!(trim(&src, &dir.join("x.mp4"), 5.0, 6.0, &[]).is_err(), "a range past the end has no frames");

        // Dropping the second audio track (e.g. the microphone).
        let mono = dir.join("one track.mp4");
        trim(&src, &mono, 1.5, 3.2, &[true, false]).unwrap();
        let f = File::open(&mono).unwrap();
        let size = f.metadata().unwrap().len();
        assert_eq!(Mp4Reader::read_header(BufReader::new(f), size).unwrap().tracks().len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
