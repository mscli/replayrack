//! The replay buffer on disk and the ffmpeg command lines around it.
//!
//! ffmpeg encodes the game window into short MPEG-TS segments that overwrite each
//! other in a ring, and keeps a list of the finished ones. Saving a replay joins the
//! newest segments covering the configured length into one MP4 without re-encoding.

use crate::editor::cut::Encoder;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Length of one segment. Every segment starts with a keyframe.
pub const SEGMENT_SECS: u32 = 1;
/// Segments kept beyond the configured length, so that a save in progress never
/// reads a segment that ffmpeg is overwriting.
const SLACK: u32 = 20;
/// The list of finished segments, written by ffmpeg into the buffer directory.
pub const LIST: &str = "segments.csv";
/// Sample format of the audio fed to ffmpeg through pipes.
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;

/// Number of segment files in the ring for a replay of `seconds`.
pub fn wrap(seconds: u32) -> u32 {
    seconds.div_ceil(SEGMENT_SECS) + SLACK
}

/// A finished segment: its file name in the buffer directory and its time range.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub file: String,
    pub start: f64,
    pub end: f64,
}

/// Parses ffmpeg's CSV segment list (`name,start,end` per line, oldest first).
pub fn parse_list(text: &str) -> Vec<Segment> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.trim().rsplitn(3, ',');
            let end = parts.next()?.parse().ok()?;
            let start = parts.next()?.parse().ok()?;
            let file = parts.next()?.trim_matches('"').to_owned();
            (!file.is_empty()).then_some(Segment { file, start, end })
        })
        .collect()
}

/// The newest contiguous segments that cover the last `seconds`, oldest first.
pub fn select(list: &[Segment], seconds: u32) -> &[Segment] {
    let Some(last) = list.last() else {
        return &[];
    };
    let mut first = list.len() - 1;
    while first > 0 {
        if last.end - list[first].start >= f64::from(seconds) {
            break;
        }
        // A gap means ffmpeg restarted; older segments belong to another recording.
        if (list[first - 1].end - list[first].start).abs() > 0.5 {
            break;
        }
        first -= 1;
    }
    &list[first..]
}

/// What to capture and how.
#[derive(Debug, Clone)]
pub struct Capture {
    pub source: Source,
    pub fps: u32,
    /// Replay length.
    pub seconds: u32,
    pub encoder: Encoder,
    /// Whether raw audio (game and microphone, already mixed) arrives on stdin.
    pub audio: bool,
    pub dir: PathBuf,
    /// Stream time zero as wall-clock time, in microseconds since the Unix epoch.
    /// Frames are stamped with their arrival time relative to it, and the audio
    /// stream starts at it, so the two line up however long ffmpeg takes to start.
    pub origin_us: u64,
}

/// Where frames come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The monitor a fullscreen game covers, by DXGI adapter and output index
    /// (Desktop Duplication). It reads the finished screen image and leaves the
    /// game's own path to the display alone; window capture instead makes the
    /// compositor present the game, which adds a frame of input latency.
    Monitor { adapter: u32, output: u32 },
    /// One window (Windows Graphics Capture): games in a window, which the
    /// compositor presents anyway, and fullscreen games Desktop Duplication cannot
    /// read.
    Window(u64),
}

fn push(args: &mut Vec<OsString>, items: &[&str]) {
    args.extend(items.iter().map(OsString::from));
}

/// Video encoder options for recording: about the quality of NVIDIA's "high"
/// setting, capped so a busy scene cannot flood the disk. A keyframe starts every
/// segment.
fn encoder_args(encoder: Encoder, fps: u32) -> Vec<String> {
    let gop = (fps * SEGMENT_SECS).to_string();
    let mut args: Vec<String> = match encoder {
        Encoder::Nvenc => vec![
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p4",
            "-rc",
            "vbr",
            "-cq",
            "23",
            "-b:v",
            "0",
            "-maxrate",
            "60M",
            "-bufsize",
            "120M",
            "-forced-idr",
            "1",
        ],
        Encoder::Amf => vec![
            "-c:v",
            "h264_amf",
            "-quality",
            "speed",
            "-rc",
            "qvbr",
            "-qvbr_quality_level",
            "23",
            "-maxrate",
            "60M",
        ],
        Encoder::Qsv => vec![
            "-c:v",
            "h264_qsv",
            "-preset",
            "faster",
            "-global_quality",
            "23",
            "-maxrate",
            "60M",
        ],
        Encoder::X264 => vec![
            "-c:v", "libx264", "-preset", "veryfast", "-crf", "21", "-maxrate", "60M", "-bufsize",
            "120M",
        ],
    }
    .into_iter()
    .map(String::from)
    .collect();
    args.extend(["-g".into(), gop.clone(), "-keyint_min".into(), gop]);
    args.push("-force_key_frames".into());
    args.push(format!("expr:gte(t,n_forced*{SEGMENT_SECS})"));
    args
}

/// The capture filter: the window at a constant frame rate, timestamped from
/// `origin_us`. Hardware encoders read the frames on the GPU; the others get them
/// in system memory.
///
/// Windows hands over a frame only once the minimum interval has passed since the
/// last one. Capped at the recording rate, a game drawing faster misses about one
/// slot in sixteen (the next frame arrives just after the interval), which shows as
/// a regular stutter. Capturing up to twice the rate leaves a fresh frame for every
/// slot; the extra frames are dropped on the GPU.
fn video_filter(c: &Capture) -> String {
    let grab = match c.source {
        // Fresh frames only (no duplicates): the fps filter below fills the gaps,
        // and polling at twice the rate leaves a fresh frame for every slot, as
        // for window capture. 8-bit output, as NVENC takes no floating-point
        // frames from an HDR desktop.
        Source::Monitor { output, .. } => format!(
            "ddagrab=output_idx={output}:framerate={}:draw_mouse=0:dup_frames=0:output_fmt=8bit",
            c.fps * 2
        ),
        Source::Window(hwnd) => format!(
            "gfxcapture=hwnd={hwnd}:max_framerate={}:capture_cursor=0",
            c.fps * 2
        ),
    };
    let mut f = format!(
        "{grab},setpts=(RTCTIME-{})/(TB*1000000),fps={fps}",
        c.origin_us,
        fps = c.fps
    );
    match c.encoder {
        Encoder::Nvenc | Encoder::Amf => {}
        Encoder::Qsv | Encoder::X264 => f.push_str(",hwdownload,format=bgra,format=nv12"),
    }
    f.push_str("[v]");
    f
}

/// ffmpeg arguments that fill the ring in `c.dir`.
pub fn capture_args(c: &Capture) -> Vec<OsString> {
    let mut args = Vec::new();
    push(
        &mut args,
        &["-hide_banner", "-nostdin", "-v", "error", "-y"],
    );
    // The filters run on the GPU; one CPU thread is enough for them.
    push(&mut args, &["-filter_threads", "1"]);
    if let Source::Monitor { adapter, .. } = c.source {
        // Duplication, filters and encoder on the GPU the monitor is attached to.
        push(
            &mut args,
            &[
                "-init_hw_device",
                &format!("d3d11va=dd:{adapter}"),
                "-filter_hw_device",
                "dd",
            ],
        );
    }
    let rate = SAMPLE_RATE.to_string();
    let channels = CHANNELS.to_string();
    if c.audio {
        push(&mut args, &["-f", "f32le", "-ar", &rate, "-ac", &channels]);
        push(&mut args, &["-thread_queue_size", "4096", "-i", "pipe:0"]);
    }
    push(
        &mut args,
        &["-filter_complex", &video_filter(c), "-map", "[v]"],
    );
    if c.audio {
        push(&mut args, &["-map", "0:a"]);
    }
    for a in encoder_args(c.encoder, c.fps) {
        args.push(a.into());
    }
    if c.audio {
        push(&mut args, &["-c:a", "aac", "-b:a", "192k"]);
    }
    let wrap = wrap(c.seconds).to_string();
    let segment = SEGMENT_SECS.to_string();
    push(
        &mut args,
        &[
            "-f",
            "segment",
            "-segment_time",
            &segment,
            "-segment_format",
            "mpegts",
            "-segment_wrap",
            &wrap,
            "-segment_list",
            LIST,
            "-segment_list_type",
            "csv",
            "-segment_list_size",
            &wrap,
            "-reset_timestamps",
            "0",
            "seg%03d.ts",
        ],
    );
    args
}

/// Seconds of footage in `segments`.
pub fn covered(segments: &[Segment]) -> f64 {
    match (segments.first(), segments.last()) {
        (Some(first), Some(last)) => last.end - first.start,
        _ => 0.0,
    }
}

/// An ffconcat list of runs of segments, oldest first. Each run is one recording,
/// given as the path of its directory relative to the list and its segments;
/// within a run the segments are joined byte for byte, and between runs the
/// timestamps are shifted to follow on.
pub fn concat_list(runs: &[(String, &[Segment])]) -> String {
    let mut text = String::from("ffconcat version 1.0\n");
    for (dir, segments) in runs.iter().filter(|r| !r.1.is_empty()) {
        let files: Vec<String> = segments
            .iter()
            .map(|s| format!("{dir}/{}", s.file))
            .collect();
        text.push_str(&format!("file 'concat:{}'\n", files.join("|")));
    }
    text
}

/// ffmpeg arguments that join the segments listed in `list` (an ffconcat file in
/// the working directory, see [`concat_list`]) into an MP4 at `out`.
pub fn join_args(list: &str, out: &Path) -> Vec<OsString> {
    let mut args = Vec::new();
    push(
        &mut args,
        &["-hide_banner", "-nostdin", "-v", "error", "-y"],
    );
    push(
        &mut args,
        &[
            "-f",
            "concat",
            "-safe",
            "0",
            "-protocol_whitelist",
            "file,concat",
        ],
    );
    push(&mut args, &["-i", list]);
    push(
        &mut args,
        &[
            "-map",
            "0",
            "-c",
            "copy",
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
        ],
    );
    args.push(out.as_os_str().to_owned());
    args
}

/// A file or folder name made from a game name: characters Windows forbids are
/// removed, and so are trailing dots and spaces.
pub fn safe_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
        .filter(|c| !c.is_control())
        .collect();
    let cleaned = cleaned.trim().trim_end_matches(['.', ' ']).to_owned();
    if cleaned.is_empty() {
        "Game".to_owned()
    } else {
        cleaned
    }
}

/// Local date and time parts for a file name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
}

/// `<root>/<Game>/<Game> 2026-12-07 21-04-33.mp4`, or with ` (2)`, ` (3)`, ...
/// for the first name for which `exists` is false. The game folder groups the
/// replays in the library the way recorders such as NVIDIA's do.
pub fn replay_path(root: &Path, game: &str, at: Stamp, exists: impl Fn(&Path) -> bool) -> PathBuf {
    let game = safe_name(game);
    let base = format!(
        "{game} {:04}-{:02}-{:02} {:02}-{:02}-{:02}",
        at.year, at.month, at.day, at.hour, at.minute, at.second
    );
    let dir = root.join(&game);
    for n in 1u32.. {
        let name = if n == 1 {
            format!("{base}.mp4")
        } else {
            format!("{base} ({n}).mp4")
        };
        let candidate = dir.join(name);
        if !exists(&candidate) {
            return candidate;
        }
    }
    unreachable!("some name is free")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(i: u32, start: f64) -> Segment {
        Segment {
            file: format!("seg{i:03}.ts"),
            start,
            end: start + 2.0,
        }
    }

    #[test]
    fn list_parsing() {
        let text = "seg000.ts,0.000000,2.000000\nseg001.ts,2.000000,4.016667\n\nbad\n";
        assert_eq!(
            parse_list(text),
            [
                Segment {
                    file: "seg000.ts".into(),
                    start: 0.0,
                    end: 2.0
                },
                Segment {
                    file: "seg001.ts".into(),
                    start: 2.0,
                    end: 4.016667
                },
            ]
        );
    }

    #[test]
    fn selection_covers_the_length() {
        let list: Vec<Segment> = (0..20).map(|i| seg(i, f64::from(i) * 2.0)).collect();
        let picked = select(&list, 10);
        assert_eq!(picked.first().unwrap().file, "seg015.ts");
        assert_eq!(picked.len(), 5);
        // Shorter buffer than asked: everything.
        assert_eq!(select(&list, 600).len(), 20);
        assert!(select(&[], 10).is_empty());
    }

    #[test]
    fn selection_stops_at_a_restart() {
        let mut list: Vec<Segment> = (0..5).map(|i| seg(i, f64::from(i) * 2.0)).collect();
        list.extend((5..8).map(|i| seg(i, 100.0 + f64::from(i) * 2.0)));
        assert_eq!(select(&list, 60).len(), 3);
    }

    #[test]
    fn ring_size() {
        assert_eq!(wrap(300), 320);
        assert_eq!(wrap(31), 51);
    }

    fn capture(audio: bool, encoder: Encoder) -> Capture {
        Capture {
            source: Source::Window(42),
            fps: 60,
            seconds: 300,
            encoder,
            audio,
            dir: PathBuf::from("buf"),
            origin_us: 7,
        }
    }

    fn joined(args: &[OsString]) -> String {
        args.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn capture_command() {
        let line = joined(&capture_args(&capture(true, Encoder::Nvenc)));
        assert!(
            line.contains(
                "-f f32le -ar 48000 -ac 2 -thread_queue_size 4096 -i pipe:0 -filter_complex \
                 gfxcapture=hwnd=42:max_framerate=120:capture_cursor=0,\
                 setpts=(RTCTIME-7)/(TB*1000000),fps=60[v] -map [v] -map 0:a"
            ),
            "{line}"
        );
        assert!(line.contains("-g 60 -keyint_min 60 -force_key_frames expr:gte(t,n_forced*1)"));
        assert!(line.contains("-c:a aac"));
        assert!(line.contains("-segment_wrap 320") && line.ends_with("seg%03d.ts"));

        let line = joined(&capture_args(&capture(true, Encoder::X264)));
        assert!(line.contains("fps=60,hwdownload,format=bgra,format=nv12[v]"));
        let line = joined(&capture_args(&capture(false, Encoder::Nvenc)));
        assert!(!line.contains("-c:a") && !line.contains("-map 0:a"));
        assert!(!line.contains("-init_hw_device"));
    }

    #[test]
    fn monitor_capture_command() {
        let mut c = capture(true, Encoder::Nvenc);
        c.source = Source::Monitor {
            adapter: 1,
            output: 0,
        };
        let line = joined(&capture_args(&c));
        assert!(
            line.contains("-init_hw_device d3d11va=dd:1 -filter_hw_device dd"),
            "{line}"
        );
        assert!(
            line.contains(
                "ddagrab=output_idx=0:framerate=120:draw_mouse=0:dup_frames=0:output_fmt=8bit,\
                 setpts=(RTCTIME-7)/(TB*1000000),fps=60[v]"
            ),
            "{line}"
        );
        assert!(!line.contains("gfxcapture"));
    }

    #[test]
    fn join_command() {
        let line = joined(&join_args("join.ffconcat", Path::new("out.part")));
        assert!(
            line.contains(
                "-f concat -safe 0 -protocol_whitelist file,concat -i join.ffconcat -map 0 -c copy"
            ),
            "{line}"
        );
        assert!(line.ends_with("-f mp4 out.part"));
    }

    #[test]
    fn concat_lists() {
        let a = [seg(7, 0.0), seg(8, 2.0)];
        let b = [seg(0, 50.0)];
        assert_eq!(
            concat_list(&[("r1".into(), &a), ("r2".into(), &[]), ("r3".into(), &b)]),
            "ffconcat version 1.0\n\
             file 'concat:r1/seg007.ts|r1/seg008.ts'\n\
             file 'concat:r3/seg000.ts'\n"
        );
        assert_eq!(covered(&a), 4.0);
        assert_eq!(covered(&[]), 0.0);
    }

    #[test]
    fn names() {
        assert_eq!(safe_name("Counter-Strike 2"), "Counter-Strike 2");
        assert_eq!(safe_name(r#"Foo: "Bar"?. "#), "Foo Bar");
        assert_eq!(safe_name("<>"), "Game");
        let at = Stamp {
            year: 2026,
            month: 12,
            day: 7,
            hour: 21,
            minute: 4,
            second: 3,
        };
        let root = Path::new("lib");
        assert_eq!(
            replay_path(root, "Overwatch", at, |_| false),
            Path::new("lib/Overwatch/Overwatch 2026-12-07 21-04-03.mp4")
        );
        let taken = root
            .join("Overwatch")
            .join("Overwatch 2026-12-07 21-04-03.mp4");
        assert_eq!(
            replay_path(root, "Overwatch", at, |p| p == taken),
            Path::new("lib/Overwatch/Overwatch 2026-12-07 21-04-03 (2).mp4")
        );
    }
}
