//! Writes encoded H.264 packets into an MP4 file without re-encoding.

use std::{fs::File, io::BufWriter, path::Path};

use mp4::{AvcConfig, FourCC, MediaConfig, Mp4Config, Mp4Sample, Mp4Writer, TrackConfig, TrackType};

/// One encoded video frame (Annex-B H.264), as produced by the encoder.
#[derive(Clone)]
pub struct Packet {
    /// Presentation time in 100 ns units (Media Foundation time).
    pub pts: i64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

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

const TIMESCALE: u32 = 90_000;

/// Writes `packets` to an MP4. The clip starts at the first keyframe.
/// `sequence_header` is the encoder's Annex-B SPS/PPS, used when the
/// keyframe does not carry them in-band.
pub fn write_mp4(
    path: &Path,
    width: u32,
    height: u32,
    fps: u32,
    sequence_header: Option<&[u8]>,
    packets: &[Packet],
) -> Result<usize, Box<dyn std::error::Error>> {
    let first = packets.iter().position(|p| p.keyframe).ok_or("no keyframe in packets")?;
    let packets = &packets[first..];
    let (sps, pps) = find_sps_pps(&packets[0].data)
        .or_else(|| sequence_header.and_then(find_sps_pps))
        .ok_or("no SPS/PPS available")?;

    let config = Mp4Config {
        major_brand: str::parse("isom")?,
        minor_version: 512,
        compatible_brands: ["isom", "iso2", "avc1", "mp41"]
            .iter()
            .map(|b| str::parse::<FourCC>(b))
            .collect::<Result<_, _>>()?,
        timescale: 1000,
    };
    let mut writer = Mp4Writer::write_start(BufWriter::new(File::create(path)?), &config)?;
    writer.add_track(&TrackConfig {
        track_type: TrackType::Video,
        timescale: TIMESCALE,
        language: "und".into(),
        media_conf: MediaConfig::AvcConfig(AvcConfig {
            width: width as u16,
            height: height as u16,
            seq_param_set: sps,
            pic_param_set: pps,
        }),
    })?;

    let base = packets[0].pts;
    let to_ticks = |pts: i64| ((pts - base).max(0) as u64) * TIMESCALE as u64 / 10_000_000;
    let nominal = TIMESCALE / fps.max(1);
    for (i, p) in packets.iter().enumerate() {
        let start = to_ticks(p.pts);
        // Durations come from timestamp deltas so dropped frames keep real-time sync.
        let duration = packets
            .get(i + 1)
            .map(|n| to_ticks(n.pts).saturating_sub(start) as u32)
            .filter(|&d| d > 0)
            .unwrap_or(nominal);
        writer.write_sample(
            1,
            &Mp4Sample {
                start_time: start,
                duration,
                rendering_offset: 0,
                is_sync: p.keyframe,
                bytes: annexb_to_avcc(&p.data).into(),
            },
        )?;
    }
    writer.write_end()?;
    Ok(packets.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: [u8; 4] = [0x67, 0x64, 0x00, 0x28];
    const PPS: [u8; 3] = [0x68, 0xee, 0x3c];

    fn annexb(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter().flat_map(|n| [&[0, 0, 0, 1][..], n].concat()).collect()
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
    fn mp4_roundtrip_starts_at_keyframe() {
        let key = annexb(&[&SPS, &PPS, &[0x65, 1, 2, 3]]);
        let delta = annexb(&[&[0x41, 4, 5]]);
        let packets: Vec<Packet> = (0..10)
            .map(|i| Packet { pts: i * 166_667, keyframe: i % 5 == 1, data: if i % 5 == 1 { key.clone() } else { delta.clone() } })
            .collect();
        let path = std::env::temp_dir().join("clipzero_mux_test.mp4");
        assert_eq!(write_mp4(&path, 64, 64, 60, None, &packets).unwrap(), 9);

        let f = File::open(&path).unwrap();
        let size = f.metadata().unwrap().len();
        let mut r = mp4::Mp4Reader::read_header(std::io::BufReader::new(f), size).unwrap();
        let track = r.tracks().get(&1).unwrap();
        assert_eq!((track.width(), track.height(), track.sample_count()), (64, 64, 9));
        let s1 = r.read_sample(1, 1).unwrap().unwrap();
        assert!(s1.is_sync);
        assert!(!r.read_sample(1, 2).unwrap().unwrap().is_sync);
        std::fs::remove_file(path).ok();
    }
}
