//! Trim range arithmetic, keyframe snapping and time labels. Pure functions.

/// Shortest selection, in seconds.
pub const MIN_LENGTH: f64 = 0.1;

/// The selected part of a clip, in seconds: `start..end` within `0..duration`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Trim {
    pub start: f64,
    pub end: f64,
    pub duration: f64,
}

impl Trim {
    /// The whole clip.
    pub fn new(duration: f64) -> Self {
        let duration = duration.max(0.0);
        Self {
            start: 0.0,
            end: duration,
            duration,
        }
    }

    pub fn length(&self) -> f64 {
        (self.end - self.start).max(0.0)
    }

    /// Whether anything is cut away.
    pub fn is_trimmed(&self) -> bool {
        self.start > 0.0 || self.end < self.duration
    }

    /// Updates the duration once it is known, keeping a full-length end at the end.
    pub fn set_duration(&mut self, duration: f64) {
        let duration = duration.max(0.0);
        if self.end >= self.duration || self.end > duration {
            self.end = duration;
        }
        self.duration = duration;
        self.start = self.start.min((self.end - MIN_LENGTH).max(0.0));
    }

    /// Sets the start (key I). A start at or past the end resets the end to the
    /// end of the clip.
    pub fn set_start(&mut self, t: f64) {
        let t = t.clamp(0.0, (self.duration - MIN_LENGTH).max(0.0));
        self.start = t;
        if self.end < t + MIN_LENGTH {
            self.end = self.duration;
        }
    }

    /// Sets the end (key O). An end at or before the start resets the start to
    /// the beginning of the clip.
    pub fn set_end(&mut self, t: f64) {
        let t = t.clamp(MIN_LENGTH.min(self.duration), self.duration);
        self.end = t;
        if self.start > t - MIN_LENGTH {
            self.start = 0.0;
        }
    }

    /// Moves the start handle, which cannot pass the end.
    pub fn drag_start(&mut self, t: f64) {
        self.start = t.clamp(0.0, (self.end - MIN_LENGTH).max(0.0));
    }

    /// Moves the end handle, which cannot pass the start.
    pub fn drag_end(&mut self, t: f64) {
        self.end = t.clamp((self.start + MIN_LENGTH).min(self.duration), self.duration);
    }
}

/// The last keyframe at or before `t` (a stream copy starts there), or `t` when
/// none is known. `keyframes` is sorted.
pub fn snap_back(keyframes: &[f64], t: f64) -> f64 {
    // A small tolerance: a handle set exactly on a keyframe stays on it.
    let i = keyframes.partition_point(|&k| k <= t + 1e-3);
    i.checked_sub(1).map_or(t, |i| keyframes[i].min(t))
}

/// Parses ffprobe's `pts_time,flags` packet lines into sorted keyframe times.
pub fn parse_keyframes(csv: &str) -> Vec<f64> {
    let mut out: Vec<f64> = csv
        .lines()
        .filter_map(|line| {
            let (time, flags) = line.trim().split_once(',')?;
            if !flags.starts_with('K') {
                return None;
            }
            time.parse::<f64>().ok().filter(|t| t.is_finite())
        })
        .collect();
    out.sort_by(f64::total_cmp);
    out.dedup();
    out
}

/// Time on a track spanning `left..left + width` (any unit) for a position `x`.
pub fn time_at(x: f32, left: f32, width: f32, duration: f64) -> f64 {
    if width <= 0.0 || !x.is_finite() {
        return 0.0;
    }
    f64::from(((x - left) / width).clamp(0.0, 1.0)) * duration.max(0.0)
}

/// Position on the track of time `t`.
pub fn x_at(t: f64, left: f32, width: f32, duration: f64) -> f32 {
    if duration <= 0.0 {
        return left;
    }
    left + width * (t / duration).clamp(0.0, 1.0) as f32
}

/// Whole tenths of a second in `t`, rounded down.
fn tenths(t: f64) -> u64 {
    (t.max(0.0) * 10.0 + 1e-6).floor() as u64
}

/// `m:ss.t` (or `h:mm:ss.t`), to a tenth of a second, rounded down.
pub fn clock(t: f64) -> String {
    clock_tenths(tenths(t))
}

fn clock_tenths(tenths: u64) -> String {
    let (s, d) = (tenths / 10, tenths % 10);
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}.{d}")
    } else {
        format!("{m}:{s:02}.{d}")
    }
}

/// The length of `start..end`, such as `12.4 s` or `1:05.0`. Computed from the
/// times as `clock` shows them, so it always equals Out minus In on screen.
pub fn length_label(start: f64, end: f64) -> String {
    let t = tenths(end).saturating_sub(tenths(start));
    if t < 600 {
        format!("{}.{} s", t / 10, t % 10)
    } else {
        clock_tenths(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_in_and_out() {
        let mut t = Trim::new(30.0);
        assert!(!t.is_trimmed());
        t.set_start(5.0);
        t.set_end(12.5);
        assert_eq!((t.start, t.end), (5.0, 12.5));
        assert!((t.length() - 7.5).abs() < 1e-9);
        assert!(t.is_trimmed());
        // An in point past the out point resets the out point to the end.
        t.set_start(20.0);
        assert_eq!((t.start, t.end), (20.0, 30.0));
        // An out point before the in point resets the in point to the start.
        t.set_end(10.0);
        assert_eq!((t.start, t.end), (0.0, 10.0));
        // Clamped to the clip.
        t.set_start(-3.0);
        t.set_end(99.0);
        assert_eq!((t.start, t.end), (0.0, 30.0));
        t.set_start(30.0);
        assert!((t.start - (30.0 - MIN_LENGTH)).abs() < 1e-9);
        assert_eq!(t.end, 30.0);
    }

    #[test]
    fn handles_cannot_cross() {
        let mut t = Trim::new(10.0);
        t.drag_start(4.0);
        t.drag_end(3.0);
        assert_eq!(t.start, 4.0);
        assert!((t.end - (4.0 + MIN_LENGTH)).abs() < 1e-9);
        t.drag_start(9.0);
        assert!((t.start - (t.end - MIN_LENGTH)).abs() < 1e-9);
        t.drag_end(50.0);
        assert_eq!(t.end, 10.0);
        t.drag_start(-1.0);
        assert_eq!(t.start, 0.0);
    }

    #[test]
    fn duration_arrives_later() {
        let mut t = Trim::new(0.0);
        t.set_duration(42.0);
        assert_eq!((t.start, t.end), (0.0, 42.0));
        t.set_end(20.0);
        t.set_duration(42.5);
        assert_eq!(t.end, 20.0);
        t.set_duration(10.0);
        assert_eq!(t.end, 10.0);
    }

    #[test]
    fn keyframes() {
        let csv = "0.000000,K__\n0.016667,___\n0.399998,K__\n0.799997,K_\nN/A,K__\n0.5\n";
        let k = parse_keyframes(csv);
        assert_eq!(k, [0.0, 0.399998, 0.799997]);
        assert_eq!(snap_back(&k, 0.5), 0.399998);
        assert_eq!(snap_back(&k, 0.3999985), 0.399998);
        assert_eq!(snap_back(&k, 10.0), 0.799997);
        assert_eq!(snap_back(&[], 3.2), 3.2);
        assert_eq!(snap_back(&[1.0], 0.5), 0.5);
    }

    #[test]
    fn track_mapping() {
        assert_eq!(time_at(100.0, 100.0, 200.0, 30.0), 0.0);
        assert_eq!(time_at(200.0, 100.0, 200.0, 30.0), 15.0);
        assert_eq!(time_at(400.0, 100.0, 200.0, 30.0), 30.0);
        assert_eq!(time_at(0.0, 100.0, 200.0, 30.0), 0.0);
        assert_eq!(time_at(150.0, 100.0, 0.0, 30.0), 0.0);
        assert_eq!(x_at(15.0, 100.0, 200.0, 30.0), 200.0);
        assert_eq!(x_at(45.0, 100.0, 200.0, 30.0), 300.0);
        assert_eq!(x_at(5.0, 100.0, 200.0, 0.0), 100.0);
    }

    #[test]
    fn labels() {
        assert_eq!(clock(0.0), "0:00.0");
        assert_eq!(clock(12.46), "0:12.4");
        assert_eq!(clock(65.0), "1:05.0");
        assert_eq!(clock(3723.95), "1:02:03.9");
        assert_eq!(clock(-1.0), "0:00.0");
        assert_eq!(clock(0.3), "0:00.3");
        assert_eq!(length_label(0.0, 7.38), "7.3 s");
        assert_eq!(length_label(0.0, 0.3), "0.3 s");
        assert_eq!(length_label(0.0, 75.0), "1:15.0");
        // In 7.75 and Out 10.74 show as 0:07.7 and 0:10.7.
        assert_eq!(length_label(7.75, 10.74), "3.0 s");
    }
}
