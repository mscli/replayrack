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
/// Segment files in the buffer directory.
pub const SEGMENTS: &str = "seg%03d.ts";
/// Sample format of the audio fed to ffmpeg through pipes.
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
/// How far ahead of its frames the audio fed through a pipe is stamped in the
/// ring, in microseconds; saves shift it back (see [`join_args`]).
///
/// The audio reaches ffmpeg about 0.1 s after the frames of the same moment
/// (the mixer waits for late packets, then encoding). ffmpeg pauses any input
/// that gets 0.1 s ahead of the stream furthest behind, and paused, the screen
/// capture misses frames: about half of them at 120 fps. Stamped ahead, the
/// audio is never the stream behind.
pub const AUDIO_LEAD_US: u64 = 300_000;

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

/// The video codec of recordings. (Not AV1: ffmpeg's MPEG-TS muxer, which the
/// segment ring relies on, does not carry it.)
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Codec {
    #[default]
    H264,
    Hevc,
}

impl Codec {
    pub fn label(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
        }
    }

    /// ffmpeg's name for `encoder` making this codec; `None` if there is none
    /// (no software encoder is fast enough for HEVC).
    pub fn encoder_name(self, encoder: Encoder) -> Option<&'static str> {
        Some(match (encoder, self) {
            (_, Codec::H264) => encoder.name(),
            (Encoder::Nvenc, Codec::Hevc) => "hevc_nvenc",
            (Encoder::Amf, Codec::Hevc) => "hevc_amf",
            (Encoder::Qsv, Codec::Hevc) => "hevc_qsv",
            (Encoder::Vaapi, Codec::Hevc) => "hevc_vaapi",
            (Encoder::X264, _) => return None,
        })
    }
}

/// What to capture and how.
#[derive(Debug, Clone)]
pub struct Capture {
    pub source: Source,
    pub fps: u32,
    /// Replay length.
    pub seconds: u32,
    pub encoder: Encoder,
    /// Must have an encoder on `encoder` (see [`Codec::encoder_name`]).
    pub codec: Codec,
    /// Whether raw audio (game and microphone, already mixed) arrives on stdin.
    pub audio: bool,
    /// The audio is game and microphone side by side (four channels), recorded
    /// as two tracks.
    pub mic_track: bool,
    pub dir: PathBuf,
    /// Where the segments go: [`SEGMENTS`] in `dir`, or named pipes that keep
    /// them in memory (a pattern with `%03d`).
    pub segments: String,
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
/// segment. The quality numbers differ per codec, as their scales do.
///
/// No B-frames on NVENC: with them, submitting a frame stalls until the encoder
/// has a group to reorder, and ffmpeg holds only two frames between the capture
/// and the encoder, so the capture waits and Desktop Duplication (which keeps
/// only the latest frame) loses frames (a quarter of them on a 4K monitor,
/// visible as judder in fullscreen recordings).
fn encoder_args(encoder: Encoder, codec: Codec, fps: u32) -> Vec<String> {
    let gop = (fps * SEGMENT_SECS).to_string();
    let name = codec.encoder_name(encoder).unwrap_or("libx264");
    let quality = match codec {
        Codec::H264 => "23",
        Codec::Hevc => "25",
    };
    let mut args: Vec<&str> = match encoder {
        Encoder::Nvenc => vec![
            "-c:v",
            name,
            "-preset",
            "p4",
            "-rc",
            "vbr",
            "-cq",
            quality,
            "-b:v",
            "0",
            "-maxrate",
            "60M",
            "-bufsize",
            "120M",
            "-forced-idr",
            "1",
            "-bf",
            "0",
        ],
        Encoder::Amf => vec![
            "-c:v",
            name,
            "-quality",
            "speed",
            "-rc",
            "qvbr",
            "-qvbr_quality_level",
            quality,
            "-maxrate",
            "60M",
        ],
        Encoder::Qsv => vec![
            "-c:v",
            name,
            "-preset",
            "faster",
            "-global_quality",
            quality,
            "-maxrate",
            "60M",
        ],
        // Constant quality; no B-frames, as for NVENC.
        Encoder::Vaapi => vec!["-c:v", name, "-rc_mode", "CQP", "-qp", quality, "-bf", "0"],
        Encoder::X264 => vec![
            "-c:v", "libx264", "-preset", "veryfast", "-crf", "21", "-maxrate", "60M", "-bufsize",
            "120M",
        ],
    }
    .into_iter()
    .collect();
    if codec == Codec::Hevc {
        // The tag Apple players need; others accept either.
        args.extend(["-tag:v", "hvc1"]);
    }
    let mut args: Vec<String> = args.into_iter().map(String::from).collect();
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
        Encoder::Qsv | Encoder::X264 | Encoder::Vaapi => {
            f.push_str(",hwdownload,format=bgra,format=nv12")
        }
    }
    f.push_str("[v]");
    f
}

/// What to capture on Linux (X11) and how. The screen is read by ffmpeg's
/// `x11grab` and the sound comes from PulseAudio or PipeWire, both as ffmpeg
/// inputs: no audio passes through ReplayRack.
#[derive(Debug, Clone, PartialEq)]
pub struct X11Capture {
    /// The X display, as `DISPLAY` names it (`:0`).
    pub display: String,
    pub source: X11Source,
    pub fps: u32,
    /// Replay length.
    pub seconds: u32,
    pub encoder: Encoder,
    /// Must have an encoder on `encoder` (see [`Codec::encoder_name`]).
    pub codec: Codec,
    /// The game's sound: `game_device` is recorded when on.
    pub desktop_audio: bool,
    /// The PulseAudio source with the game's sound: the default output's
    /// monitor (everything that plays), or with PipeWire the monitor of a sink
    /// fed with the game's streams alone (see the `pw` module).
    pub game_device: String,
    /// The default input.
    pub microphone: bool,
    /// Both sounds on, the microphone on its own track.
    pub mic_track: bool,
    pub dir: PathBuf,
    /// Stream time zero as wall-clock time, in microseconds since the Unix epoch.
    /// All inputs are stamped with the wall clock and shifted by it, so they line
    /// up with each other and with the bookmarks however long ffmpeg takes to
    /// start.
    pub origin_us: u64,
}

/// Where X11 frames come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum X11Source {
    /// A monitor's area of the screen, for a fullscreen game.
    Screen { x: i32, y: i32, w: u32, h: u32 },
    /// One window, by id: a game in a window. Follows the window as it moves,
    /// and under a compositor shows the window alone.
    Window(u32),
}

/// What to capture on Linux (Wayland) and how. The screen comes from the
/// ScreenCast portal's PipeWire stream, read by GStreamer (`pipewiresrc`, see
/// [`pipewire_source_args`]) and piped into ffmpeg as yuv4mpeg frames; the sound
/// as for [`X11Capture`].
#[derive(Debug, Clone, PartialEq)]
pub struct PipeCapture {
    pub fps: u32,
    pub seconds: u32,
    pub encoder: Encoder,
    pub codec: Codec,
    pub desktop_audio: bool,
    pub game_device: String,
    pub microphone: bool,
    pub mic_track: bool,
    pub dir: PathBuf,
    pub origin_us: u64,
}

/// PulseAudio's names for the default output's monitor and the default input;
/// PipeWire's PulseAudio server knows them too.
pub const DEFAULT_MONITOR: &str = "@DEFAULT_MONITOR@";
pub const DEFAULT_SOURCE: &str = "@DEFAULT_SOURCE@";
/// The names of ffmpeg's sound streams, by which the PipeWire graph tells them
/// apart (`media.name`).
pub const GAME_STREAM: &str = "replayrack-game";
pub const MIC_STREAM: &str = "replayrack-mic";

/// ffmpeg arguments that fill the ring in `c.dir` from an X11 screen.
pub fn x11_capture_args(c: &X11Capture) -> Vec<OsString> {
    let mut video = Vec::new();
    // The screen: frames stamped with the wall clock (x11grab's own clock is
    // the monotonic one, which the sound inputs do not share).
    push(
        &mut video,
        &[
            "-use_wallclock_as_timestamps",
            "1",
            "-f",
            "x11grab",
            "-framerate",
            &c.fps.to_string(),
            "-draw_mouse",
            "0",
        ],
    );
    let input = match c.source {
        X11Source::Screen { x, y, w, h } => {
            push(&mut video, &["-video_size", &format!("{w}x{h}")]);
            format!("{}+{x},{y}", c.display)
        }
        X11Source::Window(id) => {
            push(&mut video, &["-window_id", &id.to_string()]);
            c.display.clone()
        }
    };
    push(&mut video, &["-thread_queue_size", "64", "-i", &input]);
    let frames = match c.encoder {
        Encoder::Vaapi => "format=nv12,hwupload",
        _ => "format=nv12",
    };
    let sound = Sound {
        desktop_audio: c.desktop_audio,
        game_device: c.game_device.clone(),
        microphone: c.microphone,
        mic_track: c.mic_track,
    };
    linux_capture_args(
        &video,
        frames,
        c.encoder,
        c.codec,
        c.fps,
        c.seconds,
        c.origin_us,
        sound,
    )
}

/// ffmpeg arguments that fill the ring in `c.dir` from yuv4mpeg frames on its
/// standard input (the Wayland screen, see [`pipewire_source_args`]). The
/// compositor sends a frame only when the screen changed, so the `fps` filter
/// repeats the last one to keep the rate constant.
pub fn pipe_capture_args(c: &PipeCapture) -> Vec<OsString> {
    let mut video = Vec::new();
    push(
        &mut video,
        &[
            "-use_wallclock_as_timestamps",
            "1",
            "-f",
            "yuv4mpegpipe",
            "-thread_queue_size",
            "64",
            "-i",
            "pipe:0",
        ],
    );
    let frames = match c.encoder {
        Encoder::Vaapi => format!("fps={},format=nv12,hwupload", c.fps),
        _ => format!("fps={},format=yuv420p", c.fps),
    };
    let sound = Sound {
        desktop_audio: c.desktop_audio,
        game_device: c.game_device.clone(),
        microphone: c.microphone,
        mic_track: c.mic_track,
    };
    linux_capture_args(
        &video,
        &frames,
        c.encoder,
        c.codec,
        c.fps,
        c.seconds,
        c.origin_us,
        sound,
    )
}

/// `gst-launch-1.0` arguments that write the PipeWire stream `node` as yuv4mpeg
/// to standard output, for [`pipe_capture_args`]. `fd` is the portal's PipeWire
/// connection, inherited by the child. The compositor sends frames on change
/// only, at no fixed rate; `pipewiresrc` repeats the last one after a frame
/// interval of silence, so a still screen keeps the encoder fed, and
/// `videorate` stamps the stream with the recording rate (yuv4mpeg needs one;
/// ffmpeg times the frames by the wall clock anyway).
pub fn pipewire_source_args(fd: i32, node: u32, fps: u32) -> Vec<String> {
    let keepalive = (1000 / fps.max(1)).max(1);
    // One token per argument: gst-launch keeps each argument whole.
    [
        "-q",
        "pipewiresrc",
        &format!("fd={fd}"),
        &format!("path={node}"),
        &format!("keepalive-time={keepalive}"),
        "client-name=replayrack",
        "!",
        "videorate",
        "!",
        &format!("video/x-raw,framerate={fps}/1"),
        "!",
        "videoconvert",
        "!",
        "video/x-raw,format=I420",
        "!",
        "y4menc",
        "!",
        "fdsink",
        "fd=1",
        "sync=false",
    ]
    .iter()
    .map(|a| a.to_string())
    .collect()
}

/// Which sound inputs a Linux capture has.
#[derive(Clone)]
struct Sound {
    desktop_audio: bool,
    game_device: String,
    microphone: bool,
    mic_track: bool,
}

/// The ffmpeg command line shared by the Linux captures: `video` names the
/// video input, `frames` its filter; then the sound inputs, the wall-clock
/// alignment, the encoder and the segment ring.
#[allow(clippy::too_many_arguments)]
fn linux_capture_args(
    video: &[OsString],
    frames: &str,
    encoder: Encoder,
    codec: Codec,
    fps: u32,
    seconds: u32,
    origin_us: u64,
    sound: Sound,
) -> Vec<OsString> {
    let mut args = Vec::new();
    push(
        &mut args,
        &["-hide_banner", "-nostdin", "-v", "error", "-y"],
    );
    push(&mut args, encoder.device_args());
    args.extend(video.iter().cloned());
    // The sound: PulseAudio stamps it with the wall clock less its latency.
    let rate = SAMPLE_RATE.to_string();
    let channels = CHANNELS.to_string();
    let mut inputs = 1;
    for (on, device, name) in [
        (sound.desktop_audio, sound.game_device.as_str(), GAME_STREAM),
        (sound.microphone, DEFAULT_SOURCE, MIC_STREAM),
    ] {
        if on {
            push(
                &mut args,
                &[
                    "-f",
                    "pulse",
                    "-stream_name",
                    name,
                    "-sample_rate",
                    &rate,
                    "-channels",
                    &channels,
                ],
            );
            push(&mut args, &["-thread_queue_size", "1024", "-i", device]);
            inputs += 1;
        }
    }
    // Output time = wall time - origin, as the bookmarks are stamped.
    push(
        &mut args,
        &[
            "-copyts",
            "-output_ts_offset",
            &format!("-{}.{:06}", origin_us / 1_000_000, origin_us % 1_000_000),
        ],
    );
    push(&mut args, &["-filter:v", frames, "-map", "0:v"]);
    match (inputs, sound.mic_track) {
        (1, _) => {}
        (2, _) | (_, true) => {
            for i in 1..inputs {
                push(&mut args, &["-map", &format!("{i}:a")]);
            }
        }
        // Both sounds on one track. Its own graph: in the video's, frames would
        // wait on the sound.
        (_, false) => push(
            &mut args,
            &[
                "-filter_complex",
                "[1:a][2:a]amix=inputs=2:duration=longest:dropout_transition=0:normalize=0[a]",
                "-map",
                "[a]",
            ],
        ),
    }
    for a in encoder_args(encoder, codec, fps) {
        args.push(a.into());
    }
    if inputs > 1 {
        push(&mut args, &["-c:a", "aac", "-b:a", "192k"]);
    }
    segment_args(&mut args, seconds, SEGMENTS);
    args
}

/// Output options that write the ring of MPEG-TS segments (named by
/// `pattern`) and their list.
fn segment_args(args: &mut Vec<OsString>, seconds: u32, pattern: &str) {
    let wrap = wrap(seconds).to_string();
    let segment = SEGMENT_SECS.to_string();
    push(
        args,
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
            pattern,
        ],
    );
}

/// Splits four-channel audio (game, then microphone) into two tracks. Filters
/// per output stream, not in the video's filtergraph: there, the graph would
/// wait on the audio pipe and take video frames only when audio arrives.
pub const MIC_SPLIT: [&str; 8] = [
    "-map",
    "0:a",
    "-map",
    "0:a",
    "-filter:a:0",
    "pan=stereo|c0=c0|c1=c1",
    "-filter:a:1",
    "pan=stereo|c0=c2|c1=c3",
];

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
    let split = c.audio && c.mic_track;
    let channels = (CHANNELS * if split { 2 } else { 1 }).to_string();
    if c.audio {
        push(&mut args, &["-f", "f32le", "-ar", &rate, "-ac", &channels]);
        push(&mut args, &["-thread_queue_size", "4096", "-i", "pipe:0"]);
    }
    push(
        &mut args,
        &["-filter_complex", &video_filter(c), "-map", "[v]"],
    );
    if split {
        push(&mut args, &MIC_SPLIT);
    } else if c.audio {
        push(&mut args, &["-map", "0:a"]);
    }
    for a in encoder_args(c.encoder, c.codec, c.fps) {
        args.push(a.into());
    }
    if c.audio {
        push(&mut args, &["-c:a", "aac", "-b:a", "192k"]);
    }
    segment_args(&mut args, c.seconds, &c.segments);
    args
}

/// Seconds of footage in `segments`.
pub fn covered(segments: &[Segment]) -> f64 {
    match (segments.first(), segments.last()) {
        (Some(first), Some(last)) => last.end - first.start,
        _ => 0.0,
    }
}

/// An ffconcat list of runs of files, oldest first. Each run is one recording,
/// given as its files' paths relative to the list (see [`run_files`]); within a
/// run the files are joined byte for byte, and between runs the timestamps are
/// shifted to follow on.
pub fn concat_list(runs: &[Vec<String>]) -> String {
    let mut text = String::from("ffconcat version 1.0\n");
    for files in runs.iter().filter(|r| !r.is_empty()) {
        text.push_str(&format!("file 'concat:{}'\n", files.join("|")));
    }
    text
}

/// The paths of `segments` in the buffer directory `dir`, for [`concat_list`].
pub fn run_files(dir: &str, segments: &[Segment]) -> Vec<String> {
    segments
        .iter()
        .map(|s| format!("{dir}/{}", s.file))
        .collect()
}

/// Where marks land in a replay joined from `runs` (oldest first, as given to
/// [`concat_list`]): each run's segments, with marks in that recording's time.
/// Marks outside the joined segments are left out. Seconds from the start of the
/// replay, in order. A mark up to a segment after the end (footage still being
/// encoded) goes at the end.
pub fn place_marks(runs: &[(&[Segment], &[f64])]) -> Vec<f64> {
    let mut placed = Vec::new();
    let mut offset = 0.0;
    for (segments, marks) in runs {
        let (Some(first), Some(last)) = (segments.first(), segments.last()) else {
            continue;
        };
        let late = last.end + f64::from(SEGMENT_SECS);
        for &m in marks.iter() {
            if (first.start..=late).contains(&m) {
                placed.push(offset + m.min(last.end) - first.start);
            }
        }
        offset += covered(segments);
    }
    placed.sort_by(f64::total_cmp);
    placed
}

/// An ffmetadata file with a chapter at each mark (seconds), for `-map_chapters`;
/// `length` is the replay's length, where the last chapter ends. MP4 chapters
/// cover the whole file, so a "Start" chapter comes before the first mark
/// (otherwise that one would move to the start).
pub fn chapters(marks: &[f64], length: f64) -> String {
    let ms = |t: f64| (t * 1000.0).round() as u64;
    let mut text = String::from(";FFMETADATA1\n");
    let chapter = |text: &mut String, start: f64, end: f64, title: &str| {
        text.push_str(&format!(
            "[CHAPTER]\nTIMEBASE=1/1000\nSTART={}\nEND={}\ntitle={title}\n",
            ms(start),
            ms(end)
        ));
    };
    if let Some(&first) = marks.first().filter(|&&m| m > 0.001) {
        chapter(&mut text, 0.0, first, "Start");
    }
    for (i, &m) in marks.iter().enumerate() {
        let end = marks.get(i + 1).copied().unwrap_or(length).max(m + 0.001);
        chapter(&mut text, m, end, &format!("Bookmark {}", i + 1));
    }
    text
}

/// ffmpeg arguments that join the segments listed in `list` (an ffconcat file in
/// the working directory, see [`concat_list`]) into an MP4 at `out`, with the
/// chapters of the ffmetadata file `chapters` (see [`chapters`]) if given and
/// the audio tracks named when the microphone has its own; HEVC gets the tag
/// Apple players need. Audio stamped `audio_lead_us` ahead in the segments (see
/// [`AUDIO_LEAD_US`]) is moved back in line with the frames.
pub fn join_args(
    list: &str,
    chapters: Option<&str>,
    mic_track: bool,
    codec: Codec,
    audio_lead_us: u64,
    out: &Path,
) -> Vec<OsString> {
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
    if let Some(meta) = chapters {
        push(
            &mut args,
            &["-f", "ffmetadata", "-i", meta, "-map_chapters", "1"],
        );
    }
    push(
        &mut args,
        &["-map", "0", "-c", "copy", "-movflags", "+faststart"],
    );
    if audio_lead_us > 0 {
        let lead = audio_lead_us as f64 / 1e6;
        push(&mut args, &["-bsf:a", &format!("setts=ts=TS-{lead}/TB")]);
    }
    if mic_track {
        push(
            &mut args,
            &[
                "-metadata:s:a:0",
                "title=Game",
                "-metadata:s:a:0",
                "handler_name=Game",
                "-metadata:s:a:1",
                "title=Microphone",
                "-metadata:s:a:1",
                "handler_name=Microphone",
            ],
        );
    }
    if codec == Codec::Hevc {
        push(&mut args, &["-tag:v", "hvc1"]);
    }
    push(&mut args, &["-f", "mp4"]);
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
            codec: Codec::H264,
            audio,
            mic_track: false,
            dir: PathBuf::from("buf"),
            segments: SEGMENTS.into(),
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
        assert!(line.contains("-forced-idr 1 -bf 0 -g 60"), "{line}");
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

    fn x11(desktop_audio: bool, microphone: bool, mic_track: bool) -> X11Capture {
        X11Capture {
            display: ":1".into(),
            source: X11Source::Screen {
                x: 1920,
                y: 0,
                w: 2560,
                h: 1440,
            },
            fps: 60,
            seconds: 300,
            encoder: Encoder::X264,
            codec: Codec::H264,
            desktop_audio,
            game_device: DEFAULT_MONITOR.into(),
            microphone,
            mic_track,
            dir: PathBuf::from("buf"),
            origin_us: 1_700_000_000_250_000,
        }
    }

    #[test]
    fn x11_capture_command() {
        let line = joined(&x11_capture_args(&x11(true, false, false)));
        assert!(
            line.contains(
                "-use_wallclock_as_timestamps 1 -f x11grab -framerate 60 -draw_mouse 0 \
                 -video_size 2560x1440 -thread_queue_size 64 -i :1+1920,0 \
                 -f pulse -stream_name replayrack-game -sample_rate 48000 -channels 2 \
                 -thread_queue_size 1024 -i @DEFAULT_MONITOR@ -copyts -output_ts_offset -1700000000.250000 \
                 -filter:v format=nv12 -map 0:v -map 1:a -c:v libx264"
            ),
            "{line}"
        );
        assert!(line.contains("-g 60 -keyint_min 60 -force_key_frames expr:gte(t,n_forced*1)"));
        assert!(line.contains("-c:a aac -b:a 192k -f segment"), "{line}");
        assert!(line.contains("-segment_wrap 320") && line.ends_with("seg%03d.ts"));
        assert!(!line.contains("-vaapi_device"));

        // No sound at all.
        let line = joined(&x11_capture_args(&x11(false, false, false)));
        assert!(!line.contains("pulse") && !line.contains("-c:a"), "{line}");
        assert!(line.contains("-map 0:v -c:v"), "{line}");

        // Microphone only.
        let line = joined(&x11_capture_args(&x11(false, true, false)));
        assert!(line.contains("-i @DEFAULT_SOURCE@") && !line.contains("MONITOR"));
        assert!(line.contains("-stream_name replayrack-mic"), "{line}");
        assert!(line.contains("-map 0:v -map 1:a -c:v"), "{line}");

        // Both, mixed, and both on their own tracks.
        let line = joined(&x11_capture_args(&x11(true, true, false)));
        assert!(
            line.contains(
                "-map 0:v -filter_complex \
                 [1:a][2:a]amix=inputs=2:duration=longest:dropout_transition=0:normalize=0[a] \
                 -map [a] -c:v"
            ),
            "{line}"
        );
        let line = joined(&x11_capture_args(&x11(true, true, true)));
        assert!(line.contains("-map 0:v -map 1:a -map 2:a -c:v"), "{line}");
        assert!(!line.contains("amix"));

        // A window, on VA-API.
        let mut c = x11(false, false, false);
        c.source = X11Source::Window(0x2a0000f);
        c.encoder = Encoder::Vaapi;
        c.codec = Codec::Hevc;
        let line = joined(&x11_capture_args(&c));
        assert!(line.starts_with(
            "-hide_banner -nostdin -v error -y -vaapi_device /dev/dri/renderD128 \
             -use_wallclock_as_timestamps 1"
        ));
        assert!(
            line.contains("-draw_mouse 0 -window_id 44040207 -thread_queue_size 64 -i :1 -copyts"),
            "{line}"
        );
        assert!(
            line.contains(
                "-filter:v format=nv12,hwupload -map 0:v -c:v hevc_vaapi -rc_mode CQP -qp 25 \
                 -bf 0 -tag:v hvc1 -g 60"
            ),
            "{line}"
        );
    }

    #[test]
    fn pipe_capture_command() {
        let c = PipeCapture {
            fps: 60,
            seconds: 300,
            encoder: Encoder::X264,
            codec: Codec::H264,
            desktop_audio: true,
            game_device: "replayrack-game.monitor".into(),
            microphone: true,
            mic_track: true,
            dir: PathBuf::from("buf"),
            origin_us: 1_700_000_000_250_000,
        };
        let line = joined(&pipe_capture_args(&c));
        assert!(
            line.starts_with(
                "-hide_banner -nostdin -v error -y -use_wallclock_as_timestamps 1 \
                 -f yuv4mpegpipe -thread_queue_size 64 -i pipe:0 \
                 -f pulse -stream_name replayrack-game -sample_rate 48000 -channels 2 \
                 -thread_queue_size 1024 -i replayrack-game.monitor \
                 -f pulse -stream_name replayrack-mic -sample_rate 48000 -channels 2 \
                 -thread_queue_size 1024 -i @DEFAULT_SOURCE@ \
                 -copyts -output_ts_offset -1700000000.250000 \
                 -filter:v fps=60,format=yuv420p -map 0:v -map 1:a -map 2:a -c:v libx264"
            ),
            "{line}"
        );
        assert!(line.contains("-c:a aac -b:a 192k -f segment"), "{line}");
        assert!(line.contains("-segment_wrap 320") && line.ends_with("seg%03d.ts"));

        let mut c = c;
        c.encoder = Encoder::Vaapi;
        c.desktop_audio = false;
        c.microphone = false;
        let line = joined(&pipe_capture_args(&c));
        assert!(line.contains("-vaapi_device /dev/dri/renderD128 -use_wallclock"));
        assert!(
            line.contains("-filter:v fps=60,format=nv12,hwupload -map 0:v -c:v h264_vaapi"),
            "{line}"
        );
        assert!(!line.contains("pulse"));

        let gst = pipewire_source_args(5, 73, 60).join(" ");
        assert_eq!(
            gst,
            "-q pipewiresrc fd=5 path=73 keepalive-time=16 client-name=replayrack \
             ! videorate ! video/x-raw,framerate=60/1 \
             ! videoconvert ! video/x-raw,format=I420 ! y4menc ! fdsink fd=1 sync=false"
        );
    }

    #[test]
    fn join_command() {
        let join = |mic, codec| {
            joined(&join_args(
                "join.ffconcat",
                None,
                mic,
                codec,
                0,
                Path::new("out.part"),
            ))
        };
        let line = join(false, Codec::H264);
        assert!(!line.contains("title=Microphone"));
        assert!(!line.contains("hvc1"));
        let two = join(true, Codec::H264);
        assert!(two.contains("-metadata:s:a:1 title=Microphone"), "{two}");
        let hevc = join(false, Codec::Hevc);
        assert!(hevc.contains("-tag:v hvc1 -f mp4"), "{hevc}");
        assert!(
            line.contains(
                "-f concat -safe 0 -protocol_whitelist file,concat -i join.ffconcat -map 0 -c copy"
            ),
            "{line}"
        );
        assert!(line.ends_with("-f mp4 out.part"));
        assert!(!line.contains("setts"), "{line}");
        let led = joined(&join_args(
            "join.ffconcat",
            None,
            false,
            Codec::H264,
            AUDIO_LEAD_US,
            Path::new("out.part"),
        ));
        assert!(led.contains("-bsf:a setts=ts=TS-0.3/TB"), "{led}");
    }

    #[test]
    fn concat_lists() {
        let a = [seg(7, 0.0), seg(8, 2.0)];
        let b = [seg(0, 50.0)];
        assert_eq!(
            concat_list(&[
                run_files("r1", &a),
                run_files("r2", &[]),
                run_files("r3", &b)
            ]),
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

    fn span(start: f64, end: f64) -> Segment {
        Segment {
            file: String::new(),
            start,
            end,
        }
    }

    #[test]
    fn marks_follow_the_joined_footage() {
        // Two recordings: 10–20 s of the first, 3–8 s of the second.
        let a = [span(10.0, 15.0), span(15.0, 20.0)];
        let b = [span(3.0, 8.0)];
        let placed = place_marks(&[(&a, &[5.0, 12.5, 20.0]), (&b, &[4.0, 9.0, 9.5])]);
        // 5 s falls before what was joined, 9.5 s too long after; 9 s (just
        // after the end) goes at the end.
        assert_eq!(placed, [2.5, 10.0, 11.0, 15.0]);
    }

    #[test]
    fn chapter_file() {
        let text = chapters(&[2.5, 10.0], 15.0);
        assert!(text.starts_with(";FFMETADATA1\n"));
        assert!(text.contains("START=0\nEND=2500\ntitle=Start\n"), "{text}");
        assert!(
            text.contains("START=2500\nEND=10000\ntitle=Bookmark 1\n"),
            "{text}"
        );
        assert!(
            text.contains("START=10000\nEND=15000\ntitle=Bookmark 2\n"),
            "{text}"
        );
        // A mark at the very start needs no "Start" chapter.
        assert!(!chapters(&[0.0], 5.0).contains("Start"));
        let line = joined(&join_args(
            "j.ffconcat",
            Some("m.txt"),
            false,
            Codec::H264,
            0,
            Path::new("o"),
        ));
        assert!(
            line.contains("-f ffmetadata -i m.txt -map_chapters 1"),
            "{line}"
        );
    }
}

#[cfg(test)]
mod real {
    use super::*;
    use std::process::Command;

    /// Joins three 1-second segments with two bookmarks and reads the chapters
    /// back. `cargo test -- --ignored joined_replay_has_chapters`
    #[test]
    #[ignore = "needs ffmpeg"]
    fn joined_replay_has_chapters() {
        let dir = tempfile::tempdir().unwrap();
        let ring = dir.path().join("ring");
        std::fs::create_dir(&ring).unwrap();
        let status = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x180:r=30:d=3",
            ])
            .args([
                "-c:v",
                "libx264",
                "-g",
                "30",
                "-f",
                "segment",
                "-segment_time",
                "1",
            ])
            .args(["-segment_format", "mpegts", "-reset_timestamps", "0"])
            .args(["-segment_list_type", "csv", "-segment_list"])
            .arg(ring.join(LIST))
            .arg(ring.join("seg%03d.ts"))
            .status()
            .unwrap();
        assert!(status.success());
        let segments = parse_list(&std::fs::read_to_string(ring.join(LIST)).unwrap());
        assert!(covered(&segments) > 2.5, "{segments:?}");
        std::fs::write(
            dir.path().join("j.ffconcat"),
            concat_list(&[run_files("ring", &segments)]),
        )
        .unwrap();
        let marks = place_marks(&[(&segments, &[0.5, 2.25])]);
        std::fs::write(dir.path().join("m.txt"), chapters(&marks, 3.0)).unwrap();
        let out = dir.path().join("out.mp4");
        let status = Command::new("ffmpeg")
            .args(join_args(
                "j.ffconcat",
                Some("m.txt"),
                false,
                Codec::H264,
                0,
                &out,
            ))
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "chapter=start_time",
                "-of",
                "csv=p=0",
            ])
            .arg(&out)
            .output()
            .unwrap();
        let starts: Vec<f64> = String::from_utf8_lossy(&probe.stdout)
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect();
        assert_eq!(starts, [0.0, 0.5, 2.25]);
    }
    /// Audio stamped ahead in the ring plays in time with its frames once saved:
    /// a flash at 2 s and a beep recorded for the same moment.
    /// `cargo test -- --ignored audio_lead_is_undone_by_the_join`
    #[test]
    #[ignore = "needs ffmpeg"]
    fn audio_lead_is_undone_by_the_join() {
        let dir = tempfile::tempdir().unwrap();
        let ring = dir.path().join("ring");
        std::fs::create_dir(&ring).unwrap();
        let lead = AUDIO_LEAD_US as f64 / 1e6;
        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg("color=black:s=320x240:r=60:d=5,drawbox=c=white:t=fill:enable='between(t,2,2.2)'")
            .args(["-f", "lavfi", "-i"])
            .arg(format!(
                "aevalsrc='if(between(t,{a},{b}),sin(1000*2*PI*t),0)':s=48000:d=5",
                a = 2.0 + lead,
                b = 2.2 + lead
            ))
            .args(["-c:v", "libx264", "-g", "60", "-c:a", "aac"])
            .args([
                "-f",
                "segment",
                "-segment_time",
                "1",
                "-segment_format",
                "mpegts",
            ])
            .args([
                "-segment_list_type",
                "csv",
                "-reset_timestamps",
                "0",
                "-segment_list",
            ])
            .arg(ring.join(LIST))
            .arg(ring.join("seg%03d.ts"))
            .status()
            .unwrap();
        assert!(status.success());
        let segments = parse_list(&std::fs::read_to_string(ring.join(LIST)).unwrap());
        std::fs::write(
            dir.path().join("j.ffconcat"),
            concat_list(&[run_files("ring", &segments)]),
        )
        .unwrap();
        let out = dir.path().join("out.mp4");
        let status = Command::new("ffmpeg")
            .args(join_args(
                "j.ffconcat",
                None,
                false,
                Codec::H264,
                AUDIO_LEAD_US,
                &out,
            ))
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        // When the picture stops being black and the sound stops being silent.
        let detect = |filter: &str, key: &str| -> f64 {
            let log = Command::new("ffmpeg")
                .args(["-v", "info", "-i"])
                .arg(&out)
                .args(filter.split(' '))
                .args(["-f", "null", "-"])
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&log.stderr).into_owned();
            log.split(key)
                .nth(1)
                .and_then(|t| t.split_whitespace().next())
                .and_then(|t| t.parse().ok())
                .unwrap_or_else(|| panic!("no {key} in {log}"))
        };
        let flash = detect("-an -vf blackdetect=d=0.5:pix_th=0.1", "black_end:");
        let beep = detect("-vn -af silencedetect=d=0.5", "silence_end:");
        assert!(
            (flash - beep).abs() < 0.03,
            "flash {flash} s, beep {beep} s"
        );
    }

    /// Four channels (game left, microphone right) through the split and the
    /// join: two named tracks, each with its own sound.
    /// `cargo test -- --ignored microphone_on_its_own_track`
    #[test]
    #[ignore = "needs ffmpeg"]
    fn microphone_on_its_own_track() {
        let dir = tempfile::tempdir().unwrap();
        let ring = dir.path().join("ring");
        std::fs::create_dir(&ring).unwrap();
        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg("aevalsrc=sin(440*2*PI*t)|0|0|sin(880*2*PI*t):s=48000:d=3")
            .args(MIC_SPLIT)
            .args(["-c:a", "aac", "-f", "segment", "-segment_time", "1"])
            .args([
                "-segment_format",
                "mpegts",
                "-segment_list_type",
                "csv",
                "-segment_list",
            ])
            .arg(ring.join(LIST))
            .arg(ring.join("seg%03d.ts"))
            .status()
            .unwrap();
        assert!(status.success());
        let segments = parse_list(&std::fs::read_to_string(ring.join(LIST)).unwrap());
        std::fs::write(
            dir.path().join("j.ffconcat"),
            concat_list(&[run_files("ring", &segments)]),
        )
        .unwrap();
        let out = dir.path().join("out.mp4");
        let status = Command::new("ffmpeg")
            .args(join_args("j.ffconcat", None, true, Codec::H264, 0, &out))
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        let probe = Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "a"])
            .args(["-show_entries", "stream_tags=name", "-of", "csv=p=0"])
            .arg(&out)
            .output()
            .unwrap();
        let titles = String::from_utf8_lossy(&probe.stdout).replace('\r', "");
        assert_eq!(titles.lines().collect::<Vec<_>>(), ["Game", "Microphone"]);
        // Loudness per channel: the game is left only, the microphone right only.
        let rms = |track: &str, channel: u32| -> f64 {
            let out = Command::new("ffmpeg")
                .args(["-v", "info", "-i"])
                .arg(&out)
                .args([
                    "-map",
                    track,
                    "-af",
                    &format!("pan=mono|c0=c{channel},volumedetect"),
                ])
                .args(["-f", "null", "-"])
                .output()
                .unwrap();
            let log = String::from_utf8_lossy(&out.stderr);
            log.lines()
                .find_map(|l| l.split("mean_volume:").nth(1))
                .and_then(|v| v.trim().trim_end_matches(" dB").parse().ok())
                .unwrap_or(-91.0)
        };
        assert!(rms("0:a:0", 0) > -10.0 && rms("0:a:0", 1) < -60.0);
        assert!(rms("0:a:1", 0) < -60.0 && rms("0:a:1", 1) > -10.0);

        // The editor finds the microphone track, and not a second language.
        let no = std::sync::atomic::AtomicBool::new(false);
        assert!(crate::editor::cut::has_mic_track(&out, &no));
        let langs = dir.path().join("langs.mp4");
        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "sine=d=1"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=f=880:d=1",
                "-map",
                "0",
                "-map",
                "1",
            ])
            .args(["-metadata:s:a:1", "title=English", "-c:a", "aac"])
            .arg(&langs)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(!crate::editor::cut::has_mic_track(&langs, &no));
    }

    /// Each codec on each GPU encoder this machine has: segments made with the
    /// recording options, joined, read back. `cargo test -- --ignored codecs_record`
    #[test]
    #[ignore = "needs ffmpeg and a GPU encoder"]
    fn codecs_record_and_join() {
        for encoder in [Encoder::Nvenc, Encoder::Amf, Encoder::Qsv] {
            for codec in [Codec::H264, Codec::Hevc] {
                if !crate::editor::cut::can_encode(codec, encoder) {
                    println!("{encoder:?} {codec:?}: not available");
                    continue;
                }
                let dir = tempfile::tempdir().unwrap();
                let ring = dir.path().join("ring");
                std::fs::create_dir(&ring).unwrap();
                let mut cmd = Command::new("ffmpeg");
                cmd.args([
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=s=1280x720:r=60:d=3",
                ])
                .args(["-pix_fmt", "nv12"])
                .args(encoder_args(encoder, codec, 60))
                .args([
                    "-f",
                    "segment",
                    "-segment_time",
                    "1",
                    "-segment_format",
                    "mpegts",
                ])
                .args(["-segment_list_type", "csv", "-segment_list"])
                .arg(ring.join(LIST))
                .arg(ring.join("seg%03d.ts"));
                let out = cmd.output().unwrap();
                assert!(
                    out.status.success(),
                    "{encoder:?} {codec:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let segments = parse_list(&std::fs::read_to_string(ring.join(LIST)).unwrap());
                std::fs::write(
                    dir.path().join("j.ffconcat"),
                    concat_list(&[run_files("ring", &segments)]),
                )
                .unwrap();
                let mp4 = dir.path().join("out.mp4");
                let status = Command::new("ffmpeg")
                    .args(join_args("j.ffconcat", None, false, codec, 0, &mp4))
                    .current_dir(dir.path())
                    .status()
                    .unwrap();
                assert!(status.success(), "{encoder:?} {codec:?}: join failed");
                let probe = Command::new("ffprobe")
                    .args(["-v", "error", "-select_streams", "v:0"])
                    .args([
                        "-show_entries",
                        "stream=codec_name,codec_tag_string:format=duration",
                    ])
                    .args(["-of", "default=noprint_wrappers=1"])
                    .arg(&mp4)
                    .output()
                    .unwrap();
                let info = String::from_utf8_lossy(&probe.stdout).replace('\r', "");
                let size = std::fs::metadata(&mp4).unwrap().len();
                println!(
                    "{encoder:?} {codec:?}: {} bytes, {}",
                    size,
                    info.replace('\n', " ")
                );
                let want = match codec {
                    Codec::H264 => "codec_name=h264",
                    Codec::Hevc => "codec_name=hevc",
                };
                assert!(info.contains(want), "{info}");
                if codec == Codec::Hevc {
                    assert!(info.contains("codec_tag_string=hvc1"), "{info}");
                }
            }
        }
    }
}
