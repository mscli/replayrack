//! Duration lookup.

use std::path::Path;

/// Duration of a clip in milliseconds, or `None` if it cannot be read.
pub fn duration_ms(path: &Path) -> Option<u32> {
    super::platform::duration_ms(path)
}

/// Result of a duration lookup, passed on to thumbnail generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    NotTried,
    Failed,
    Found(u32),
}

/// Converts 100 ns units (`System.Media.Duration`) to milliseconds.
pub fn hns_to_ms(hns: u64) -> Option<u32> {
    (hns > 0).then(|| u32::try_from(hns / 10_000).unwrap_or(u32::MAX))
}

/// Parses a duration in seconds as printed by `ffprobe`.
pub fn secs_to_ms(text: &str) -> Option<u32> {
    let secs: f64 = text.trim().parse().ok()?;
    (secs.is_finite() && secs > 0.0).then(|| (secs * 1000.0).round().min(u32::MAX as f64) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions() {
        assert_eq!(hns_to_ms(0), None);
        assert_eq!(hns_to_ms(123_456_789), Some(12_345));
        assert_eq!(hns_to_ms(u64::MAX), Some(u32::MAX));
        assert_eq!(secs_to_ms("12.3456\n"), Some(12_346));
        assert_eq!(secs_to_ms("N/A"), None);
        assert_eq!(secs_to_ms("0"), None);
        assert_eq!(secs_to_ms(""), None);
    }
}
