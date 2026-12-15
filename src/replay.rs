//! Rolling replay buffer of compressed packets, bounded by duration.
//!
//! Memory is bounded at roughly `(seconds + 1 GOP) * bitrate`: whole GOPs are
//! evicted once the next GOP alone still covers the configured duration, so the
//! buffer always starts on a keyframe and a save never needs re-encoding.

use std::collections::VecDeque;

use crate::mux::{Clip, Packet};

pub struct Replay {
    duration: i64,
    video: VecDeque<Packet>,
    /// Timestamps of the keyframes in `video`, oldest first, so eviction never scans the buffer.
    keys: VecDeque<i64>,
    audio: Vec<VecDeque<Packet>>,
    bytes: usize,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: crate::mux::Codec,
    pub sequence_header: Option<Vec<u8>>,
}

impl Replay {
    pub fn new(seconds: u32, audio_tracks: usize) -> Self {
        Self {
            duration: seconds as i64 * 10_000_000,
            video: VecDeque::new(),
            keys: VecDeque::new(),
            audio: (0..audio_tracks).map(|_| VecDeque::new()).collect(),
            bytes: 0,
            width: 0,
            height: 0,
            fps: 0,
            codec: Default::default(),
            sequence_header: None,
        }
    }

    pub fn push_video(&mut self, p: Packet) {
        self.bytes += p.data.len();
        let newest = p.pts;
        if p.keyframe {
            self.keys.push_back(p.pts);
        }
        self.video.push_back(p);
        // Drop the oldest GOP while the following keyframe is still at or before the window start.
        loop {
            // The first keyframe after the oldest packet.
            let next = if self.video.front().is_some_and(|p| p.keyframe) { self.keys.get(1) } else { self.keys.front() };
            match next {
                Some(&k) if k <= newest - self.duration => self.pop_video_before(k),
                _ => break,
            }
        }
        // Hard memory bound even if keyframes stop arriving: drop the oldest frames
        // (the clip then starts at the next keyframe, or there is nothing to save).
        self.pop_video_before(newest - 2 * self.duration);
        let oldest = self.video.front().map_or(newest, |p| p.pts);
        for track in &mut self.audio {
            Self::trim(track, oldest, &mut self.bytes);
        }
    }

    pub fn push_audio(&mut self, track: usize, p: Packet) {
        self.bytes += p.data.len();
        let cutoff = self.video.front().map_or(p.pts - self.duration, |v| v.pts);
        self.audio[track].push_back(p);
        Self::trim(&mut self.audio[track], cutoff, &mut self.bytes);
    }

    fn pop_video_before(&mut self, pts: i64) {
        while self.video.front().is_some_and(|p| p.pts < pts) {
            let old = self.video.pop_front().unwrap();
            self.bytes -= old.data.len();
            if old.keyframe {
                self.keys.pop_front();
            }
        }
    }

    fn trim(track: &mut VecDeque<Packet>, cutoff: i64, bytes: &mut usize) {
        while track.front().is_some_and(|a| a.pts < cutoff) {
            *bytes -= track.pop_front().unwrap().data.len();
        }
    }

    /// The most seconds it ever holds (the hard bound in [`Self::push_video`]).
    pub fn max_seconds(&self) -> i64 {
        2 * self.duration / 10_000_000
    }

    /// Bytes of compressed data currently held.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Seconds of video currently held.
    pub fn seconds(&self) -> f64 {
        match (self.video.front(), self.video.back()) {
            (Some(a), Some(b)) => (b.pts - a.pts) as f64 / 1e7,
            _ => 0.0,
        }
    }

    /// Cheap copy of the buffer contents (packet data is reference-counted).
    pub fn clip(&self) -> Option<Clip> {
        if self.keys.is_empty() {
            return None;
        }
        Some(Clip {
            codec: self.codec,
            entry: None,
            width: self.width,
            height: self.height,
            fps: self.fps,
            sequence_header: self.sequence_header.clone(),
            video: self.video.iter().cloned().collect(),
            audio: self.audio.iter().map(|t| t.iter().cloned().collect()).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pts: i64, keyframe: bool) -> Packet {
        Packet { pts, keyframe, data: vec![0u8; 100].into() }
    }

    #[test]
    fn keeps_duration_plus_at_most_one_gop_starting_on_keyframe() {
        let mut r = Replay::new(3, 1);
        // 10 s at 60 fps, keyframe every 60 frames; audio every ~21 ms.
        for i in 0..600i64 {
            let pts = i * 10_000_000 / 60;
            r.push_video(p(pts, i % 60 == 0));
            r.push_audio(0, p(pts, true));
            let s = r.seconds();
            assert!(s < 4.0 + 1e-9, "held {s}s at frame {i}");
            if i >= 180 {
                assert!(s >= 3.0 - 1e-9, "held only {s}s at frame {i}");
            }
            assert!(r.video[0].keyframe);
            assert!(r.audio[0].front().unwrap().pts >= r.video[0].pts);
        }
        let expected = (r.video.len() + r.audio[0].len()) * 100;
        assert_eq!(r.bytes(), expected);
        let clip = r.clip().unwrap();
        assert_eq!(clip.video.len(), r.video.len());
    }

    #[test]
    fn empty_and_audio_before_first_video() {
        let mut r = Replay::new(5, 1);
        assert!(r.clip().is_none());
        assert_eq!(r.seconds(), 0.0);
        // Audio arriving before the video pipeline starts is kept, then trimmed to the first frame.
        for i in 0..20 {
            r.push_audio(0, p(i * 200_000, true)); // 0.0 ..= 3.8 s
        }
        assert_eq!(r.audio[0].len(), 20);
        r.push_video(p(2_000_000, true));
        assert!(r.audio[0].iter().all(|a| a.pts >= 2_000_000));
        assert_eq!(r.clip().unwrap().audio[0].len(), 10);
    }

    #[test]
    fn memory_stays_bounded_without_further_keyframes() {
        let mut r = Replay::new(5, 0);
        // Only the very first frame is a keyframe (an encoder ignoring the GOP size).
        for i in 0..60 * 60i64 {
            r.push_video(p(i * 10_000_000 / 60, i == 0));
            assert!(r.seconds() <= 10.0 + 1e-9);
        }
        assert_eq!(r.bytes(), r.video.len() * 100);
        // The only keyframe was evicted, so there is nothing decodable to save.
        assert!(r.clip().is_none());
    }
}
