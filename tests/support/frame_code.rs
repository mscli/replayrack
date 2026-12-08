//! The frame code drawn by `examples/test_game.rs` and read back from recordings
//! by `tests/recorder_e2e.rs`: 24 vertical black or white bars spelling the time in
//! 1/120 s (bits 0–19), the game's id (bits 20–22) and an even parity bit (23).

#![allow(dead_code)]

/// Frame code ticks per second.
pub const TICKS: u32 = 120;
/// Bars across the frame.
pub const BARS: usize = 24;

/// The bars for `tick` of game `id`: true is white.
pub fn encode(tick: u32, id: u32) -> [bool; BARS] {
    let mut value = (tick & 0xF_FFFF) | ((id & 7) << 20);
    if !value.count_ones().is_multiple_of(2) {
        value |= 1 << 23;
    }
    std::array::from_fn(|i| value & (1 << i) != 0)
}

/// `(tick, id)` from the brightness at the centre of each bar, or `None` when a
/// bar is neither clearly black nor white or the parity is wrong (not a frame of
/// the test game, or one torn between two codes).
pub fn decode(levels: &[u8; BARS]) -> Option<(u32, u32)> {
    let mut value = 0u32;
    for (i, &l) in levels.iter().enumerate() {
        match l {
            0..=70 => {}
            185..=255 => value |= 1 << i,
            _ => return None,
        }
    }
    // Ids start at 1: an all-black screen would read as tick 0 of game 0.
    let id = (value >> 20) & 7;
    (value.count_ones().is_multiple_of(2) && id != 0).then_some((value & 0xF_FFFF, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        for (tick, id) in [(0, 1), (1, 1), (119, 2), (0xF_FFFF, 7), (12345, 3)] {
            let levels = encode(tick, id).map(|b| if b { 235 } else { 16 });
            assert_eq!(decode(&levels), Some((tick, id)));
        }
        let mut torn = encode(5, 1).map(|b| if b { 235 } else { 16 });
        torn[3] = 128;
        assert_eq!(decode(&torn), None);
        // One bar read wrong fails the parity.
        let mut flipped = encode(5, 1).map(|b| if b { 235 } else { 16 });
        flipped[3] = 251 - flipped[3];
        assert_eq!(decode(&flipped), None);
        assert_eq!(decode(&[16; BARS]), None);
    }
}
