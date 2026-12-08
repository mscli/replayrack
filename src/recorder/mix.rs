//! Turns audio packets from several sources (game, microphone) into one stream
//! at the exact real-time rate. ffmpeg timestamps raw audio by sample count, so
//! each packet is placed by its capture time rather than by arrival: queueing and
//! bursts then cannot shift the sound against the picture. Overlapping packets of
//! different sources add up; gaps (an idle source delivers nothing) are silence.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Clock ticks per second: 100 ns units, as WASAPI reports capture times.
pub const TICKS: u64 = 10_000_000;

/// Interleaved samples captured at `at` (ticks of the system performance counter).
#[derive(Debug, Clone, PartialEq)]
pub struct Packet {
    pub at: u64,
    pub samples: Vec<f32>,
}

/// Packets captured by one source and not yet mixed.
pub type Shared = Arc<Mutex<Vec<Packet>>>;

/// How far the stream trails real time, so packets that arrive a little late are
/// still mixed in place.
const LATENCY: u64 = TICKS * 60 / 1000;
/// Packets stamped further ahead than this are wrong and ignored.
const MAX_AHEAD: u64 = TICKS * 2;

pub struct Mixer {
    /// Clock time of stream position zero.
    start: u64,
    rate: u64,
    channels: usize,
    /// Frames emitted so far.
    written: u64,
    /// Mixed samples from position `written` on.
    pending: VecDeque<f32>,
}

impl Mixer {
    /// A stream whose position zero is clock time `start`, of which `written`
    /// frames were already emitted.
    pub fn new(start: u64, rate: u32, channels: u16, written: u64) -> Self {
        Self {
            start,
            rate: u64::from(rate),
            channels: usize::from(channels),
            written,
            pending: VecDeque::new(),
        }
    }

    fn frame_at(&self, at: u64) -> i64 {
        let ticks = at as i128 - self.start as i128;
        (ticks * self.rate as i128 / TICKS as i128) as i64
    }

    /// Adds a packet at the position of its capture time. The part before what
    /// was already emitted is dropped.
    pub fn add(&mut self, packet: &Packet) {
        let offset = self.frame_at(packet.at) - self.written as i64;
        if offset > (MAX_AHEAD * self.rate / TICKS) as i64 {
            return;
        }
        let skip = (-offset).max(0) as usize * self.channels;
        let first = offset.max(0) as usize * self.channels;
        let Some(samples) = packet.samples.get(skip..) else {
            return;
        };
        let end = first + samples.len();
        if self.pending.len() < end {
            self.pending.resize(end, 0.0);
        }
        for (slot, s) in self.pending.range_mut(first..end).zip(samples) {
            *slot += s;
        }
    }

    /// Frames to emit at clock time `now` to keep the stream at the real-time rate.
    pub fn due(&self, now: u64) -> usize {
        let target = self.frame_at(now.saturating_sub(LATENCY)).max(0) as u64;
        target.saturating_sub(self.written) as usize
    }

    /// The next `frames` frames, silence where nothing was captured.
    pub fn take(&mut self, frames: usize, out: &mut Vec<f32>) {
        let samples = frames * self.channels;
        out.clear();
        let n = samples.min(self.pending.len());
        out.extend(self.pending.drain(..n).map(|s| s.clamp(-1.0, 1.0)));
        out.resize(samples, 0.0);
        self.written += frames as u64;
    }
}

/// Little-endian bytes of `samples`, as ffmpeg's `f32le` reads them.
/// Frames of `a` and `b` (`channels` each) side by side: each output frame is a
/// frame of `a` followed by one of `b`. The shorter is padded with silence.
pub fn interleave(a: &[f32], b: &[f32], channels: usize, out: &mut Vec<f32>) {
    out.clear();
    let frames = a.len().max(b.len()) / channels;
    for f in 0..frames {
        for src in [a, b] {
            for c in 0..channels {
                out.push(src.get(f * channels + c).copied().unwrap_or(0.0));
            }
        }
    }
}

pub fn to_bytes(samples: &[f32], bytes: &mut Vec<u8>) {
    bytes.clear();
    bytes.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_by_side() {
        let mut out = Vec::new();
        interleave(&[1.0, 2.0, 3.0, 4.0], &[5.0, 6.0], 2, &mut out);
        assert_eq!(out, [1.0, 2.0, 5.0, 6.0, 3.0, 4.0, 0.0, 0.0]);
    }

    /// 1 kHz stream, one channel: one frame per millisecond (10,000 ticks).
    fn mixer() -> Mixer {
        Mixer::new(0, 1000, 1, 0)
    }

    fn ms(n: u64) -> u64 {
        n * TICKS / 1000
    }

    #[test]
    fn due_follows_the_clock() {
        let mut m = mixer();
        assert_eq!(m.due(ms(60)), 0);
        assert_eq!(m.due(ms(70)), 10);
        let mut out = Vec::new();
        m.take(10, &mut out);
        assert_eq!(out, [0.0; 10]);
        assert_eq!(m.due(ms(70)), 0);
        assert_eq!(m.due(ms(75)), 5);
    }

    #[test]
    fn packets_land_at_their_capture_time() {
        let mut m = mixer();
        // Arrives in the wrong order and late: positions come from the stamps.
        m.add(&Packet {
            at: ms(5),
            samples: vec![0.5, 0.5],
        });
        m.add(&Packet {
            at: ms(2),
            samples: vec![0.25],
        });
        // A second source overlapping the first adds up, clamped.
        m.add(&Packet {
            at: ms(6),
            samples: vec![0.75, 0.25],
        });
        let mut out = Vec::new();
        m.take(9, &mut out);
        assert_eq!(out, [0.0, 0.0, 0.25, 0.0, 0.0, 0.5, 1.0, 0.25, 0.0]);
    }

    #[test]
    fn late_parts_and_bogus_stamps_are_dropped() {
        let mut m = mixer();
        let mut out = Vec::new();
        m.take(4, &mut out);
        // Frames 2 and 3 were already emitted; 4 and 5 remain.
        m.add(&Packet {
            at: ms(2),
            samples: vec![1.0, 1.0, 0.5, 0.5],
        });
        m.add(&Packet {
            at: ms(10_000),
            samples: vec![1.0],
        });
        m.take(3, &mut out);
        assert_eq!(out, [0.5, 0.5, 0.0]);
        assert!(m.pending.is_empty());
    }

    #[test]
    fn stereo_and_written_offset() {
        let mut m = Mixer::new(ms(100), 1000, 2, 5);
        m.add(&Packet {
            at: ms(106),
            samples: vec![0.1, 0.2],
        });
        let mut out = Vec::new();
        m.take(2, &mut out);
        assert_eq!(out, [0.0, 0.0, 0.1, 0.2]);
    }

    #[test]
    fn bytes() {
        let mut b = Vec::new();
        to_bytes(&[1.0, -0.5], &mut b);
        assert_eq!(b, [0, 0, 128, 63, 0, 0, 0, 191]);
    }
}
