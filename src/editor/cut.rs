//! Saving a cut with ffmpeg: output naming, argument builders, hardware encoder
//! detection and the background save with progress and cancellation.
//!
//! The cut is written to a hidden temporary file (an extension the library
//! ignores) and moved into place under a free name when complete, so the watcher
//! sees one finished file. The source is never written to.

use crate::media::process::{run_cancellable, run_streaming, RunError};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// How a cut is saved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SaveMode {
    /// Stream copy: instant and lossless, but starts at the keyframe at or before
    /// the in point.
    #[default]
    Fast,
    /// Re-encodes the video for frame-exact cuts; audio is copied.
    Precise,
}

/// A video encoder for precise cuts, in order of preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Encoder {
    Nvenc,
    Qsv,
    Amf,
    /// Linux: AMD and Intel GPUs through VA-API.
    Vaapi,
    X264,
}

impl Encoder {
    /// The hardware encoders of this platform, in order of preference.
    #[cfg(target_os = "linux")]
    const HARDWARE: &'static [Encoder] = &[Encoder::Nvenc, Encoder::Vaapi];
    #[cfg(not(target_os = "linux"))]
    const HARDWARE: &'static [Encoder] = &[Encoder::Nvenc, Encoder::Qsv, Encoder::Amf];

    pub fn name(self) -> &'static str {
        match self {
            Encoder::Nvenc => "h264_nvenc",
            Encoder::Qsv => "h264_qsv",
            Encoder::Amf => "h264_amf",
            Encoder::Vaapi => "h264_vaapi",
            Encoder::X264 => "libx264",
        }
    }

    /// Input options that open the encoder's device, where it needs one.
    pub fn device_args(self) -> &'static [&'static str] {
        match self {
            Encoder::Vaapi => &["-vaapi_device", "/dev/dri/renderD128"],
            _ => &[],
        }
    }

    /// Output options that hand the encoder frames in a format it takes.
    fn frame_args(self) -> &'static [&'static str] {
        match self {
            Encoder::Vaapi => &["-vf", "format=nv12,hwupload"],
            _ => &["-pix_fmt", "yuv420p"],
        }
    }

    /// Codec options: a fast preset at a quality close to typical recordings (the
    /// hardware settings give about the bitrate of a 1440p60 game recording).
    fn args(self) -> &'static [&'static str] {
        match self {
            Encoder::Nvenc => &[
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
            ],
            Encoder::Qsv => &[
                "-c:v",
                "h264_qsv",
                "-preset",
                "faster",
                "-global_quality",
                "23",
            ],
            Encoder::Amf => &[
                "-c:v", "h264_amf", "-quality", "speed", "-rc", "cqp", "-qp_i", "20", "-qp_p", "22",
            ],
            Encoder::Vaapi => &["-c:v", "h264_vaapi", "-rc_mode", "CQP", "-qp", "20"],
            Encoder::X264 => &["-c:v", "libx264", "-preset", "veryfast", "-crf", "18"],
        }
    }
}

/// `<stem> (cut).<ext>`, then `(cut 2)`, `(cut 3)`, ... : the first name for which
/// `exists` is false.
pub fn output_path(src: &Path, exists: impl Fn(&Path) -> bool) -> PathBuf {
    let ext = src
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_else(|| "mp4".into());
    labelled_path(src, "cut", &ext, exists)
}

/// `<stem> (<label>).<ext>`, then `(<label> 2)`, ... : the first name for which
/// `exists` is false.
pub fn labelled_path(
    src: &Path,
    label: &str,
    ext: &str,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".into());
    for n in 1u32.. {
        let suffix = if n == 1 {
            label.to_owned()
        } else {
            format!("{label} {n}")
        };
        let candidate = src.with_file_name(format!("{stem} ({suffix}).{ext}"));
        if !exists(&candidate) {
            return candidate;
        }
    }
    unreachable!("some name is free")
}

/// The hidden file ffmpeg writes to before the cut is moved to `out`.
pub fn temp_path(out: &Path) -> PathBuf {
    let name = out
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    out.with_file_name(format!(".{name}.replayrack-part"))
}

/// ffmpeg's muxer for an output extension (the temporary file has none it knows).
pub fn muxer(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "mkv" => "matroska",
        "webm" => "webm",
        "mov" => "mov",
        "avi" => "avi",
        _ => "mp4",
    }
}

fn secs(t: f64) -> String {
    format!("{:.3}", t.max(0.0))
}

fn common(src: &Path, start: f64, end: f64) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "-nostdin",
        "-hide_banner",
        "-v",
        "error",
        "-progress",
        "pipe:1",
        "-nostats",
        "-ss",
        &secs(start),
        "-to",
        &secs(end),
        "-i",
    ]
    .map(Into::into)
    .into();
    args.push(src.as_os_str().to_owned());
    args
}

fn finish(args: &mut Vec<OsString>, out: &Path, format: &str) {
    for a in ["-f", format, "-y"] {
        args.push(a.into());
    }
    args.push(out.as_os_str().to_owned());
}

/// Lossless stream copy of `start..end` (all video and audio streams). Data
/// streams are left out: an MP4's chapter track would be copied as one, beside
/// the chapters the muxer writes, and keep the source's length.
pub fn fast_args(src: &Path, start: f64, end: f64, out: &Path, format: &str) -> Vec<OsString> {
    let mut args = common(src, start, end);
    for a in [
        "-map",
        "0",
        "-map",
        "-0:d?",
        "-c",
        "copy",
        "-avoid_negative_ts",
        "make_zero",
    ] {
        args.push(a.into());
    }
    finish(&mut args, out, format);
    args
}

/// Frame-exact cut: the first video stream re-encoded with `encoder`, every audio
/// stream copied.
pub fn precise_args(
    src: &Path,
    start: f64,
    end: f64,
    out: &Path,
    format: &str,
    encoder: Encoder,
) -> Vec<OsString> {
    let mut args = common(src, start, end);
    args.splice(0..0, encoder.device_args().iter().map(OsString::from));
    for a in ["-map", "0:v:0", "-map", "0:a?"] {
        args.push(a.into());
    }
    for a in encoder.args() {
        args.push(a.into());
    }
    for a in encoder.frame_args() {
        args.push(a.into());
    }
    for a in ["-c:a", "copy"] {
        args.push(a.into());
    }
    finish(&mut args, out, format);
    args
}

/// `args` (from [`fast_args`] or [`precise_args`]) without the second audio
/// track: an exclusion after the last `-map`.
pub fn without_mic(mut args: Vec<OsString>) -> Vec<OsString> {
    if let Some(i) = args.iter().rposition(|a| a == "-map") {
        args.splice(i + 2..i + 2, ["-map".into(), "-0:a:1?".into()]);
    }
    args
}

/// Whether the second audio track of `src` is the recorder's microphone track
/// (named so); other clips with several tracks (languages, say) are left alone.
pub fn has_mic_track(src: &Path, cancel: &AtomicBool) -> bool {
    let mut cmd = Command::new("ffprobe");
    cmd.args(["-v", "error", "-select_streams", "a:1"])
        .args(["-show_entries", "stream_tags", "-of", "csv=p=0"])
        .arg(src);
    run_cancellable(&mut cmd, Some(cancel))
        .is_ok_and(|out| is_mic_tags(&String::from_utf8_lossy(&out)))
}

/// ffprobe's tag values for one track, comma-separated: does one name the
/// microphone?
fn is_mic_tags(text: &str) -> bool {
    text.split([',', '\n', '\r'])
        .any(|v| v.trim() == "Microphone")
}

/// Output time in seconds from one `-progress` line (`out_time_us=...`).
pub fn parse_progress(line: &str) -> Option<f64> {
    let (key, value) = line.trim().split_once('=')?;
    match key {
        // Both are microseconds (`out_time_ms` is misnamed in ffmpeg).
        "out_time_us" | "out_time_ms" => value.parse::<i64>().ok().map(|us| us.max(0) as f64 / 1e6),
        _ => None,
    }
}

/// The encoders ffmpeg lists (`ffmpeg -encoders`) among `wanted`.
pub fn listed_encoders(list: &str, wanted: &[Encoder]) -> Vec<Encoder> {
    wanted
        .iter()
        .copied()
        .filter(|e| {
            list.lines()
                .any(|l| l.split_whitespace().nth(1) == Some(e.name()))
        })
        .collect()
}

/// The best working encoder: the first hardware encoder that ffmpeg lists and that
/// can encode a test frame on this machine, else libx264. Probed once per run.
pub fn best_encoder() -> Encoder {
    static BEST: OnceLock<Encoder> = OnceLock::new();
    *BEST.get_or_init(|| {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-hide_banner", "-encoders"]);
        let Ok(list) = run_cancellable(&mut cmd, None) else {
            return Encoder::X264;
        };
        let list = String::from_utf8_lossy(&list);
        listed_encoders(&list, Encoder::HARDWARE)
            .into_iter()
            .find(|&e| {
                let mut cmd = Command::new("ffmpeg");
                cmd.args(["-nostdin", "-v", "error"])
                    .args(e.device_args())
                    .args(["-f", "lavfi", "-i"])
                    .arg("color=c=black:s=256x144:r=30:d=0.2")
                    .args(e.args())
                    .args(e.frame_args())
                    .args(["-f", "null", "-"]);
                run_cancellable(&mut cmd, None).is_ok()
            })
            .unwrap_or(Encoder::X264)
    })
}

/// Whether `encoder` can make `codec` here: a short test encode, once per pair.
pub fn can_encode(codec: crate::recorder::buffer::Codec, encoder: Encoder) -> bool {
    use std::collections::HashMap;
    use std::sync::Mutex;
    static KNOWN: OnceLock<Mutex<HashMap<(crate::recorder::buffer::Codec, Encoder), bool>>> =
        OnceLock::new();
    let known = KNOWN.get_or_init(Default::default);
    if let Some(&ok) = known
        .lock()
        .ok()
        .and_then(|k| k.get(&(codec, encoder)).copied())
        .as_ref()
    {
        return ok;
    }
    let ok = codec.encoder_name(encoder).is_some_and(|name| {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-nostdin", "-v", "error"])
            .args(encoder.device_args())
            .args(["-f", "lavfi", "-i"])
            .arg("color=c=black:s=256x144:r=30:d=0.2")
            .args(["-c:v", name])
            .args(encoder.frame_args())
            .args(["-f", "null", "-"]);
        run_cancellable(&mut cmd, None).is_ok()
    });
    if let Ok(mut k) = known.lock() {
        k.insert((codec, encoder), ok);
    }
    ok
}

/// A cut to save.
#[derive(Debug, Clone)]
pub struct SaveJob {
    pub src: PathBuf,
    pub start: f64,
    pub end: f64,
    pub mode: SaveMode,
    /// Leaves out the second audio track (the recorder's microphone track).
    pub drop_mic: bool,
}

/// A running save: progress, cancellation and the result.
pub struct Saving {
    /// Done fraction in thousandths.
    progress: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
    result: crossbeam_channel::Receiver<Result<PathBuf, String>>,
    pub mode: SaveMode,
}

impl Saving {
    pub fn progress(&self) -> f32 {
        self.progress.load(Ordering::Relaxed) as f32 / 1000.0
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// The outcome once finished: the new file, or an error to show.
    pub fn poll(&self) -> Option<Result<PathBuf, String>> {
        self.result.try_recv().ok()
    }
}

#[cfg(test)]
impl Saving {
    /// A save whose result is sent through `result` by the test.
    pub fn for_test(result: crossbeam_channel::Receiver<Result<PathBuf, String>>) -> Self {
        Self {
            progress: Arc::new(AtomicU32::new(0)),
            cancel: Arc::new(AtomicBool::new(false)),
            result,
            mode: SaveMode::Fast,
        }
    }
}

impl Drop for Saving {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Starts saving `job` on a new thread; `ctx` is woken for progress (at most 10
/// times a second) and when done.
pub fn save(job: SaveJob, ctx: egui::Context) -> Saving {
    let mode = job.mode;
    spawn("cut", mode, ctx.clone(), move |progress, cancel| {
        run(&job, progress, cancel, &ctx)
    })
}

/// Runs `work` on a new thread named `name` as a [`Saving`]: `work` reports its
/// progress in thousandths and stops when the flag is set. `ctx` is woken when
/// it is done.
pub fn spawn(
    name: &str,
    mode: SaveMode,
    ctx: egui::Context,
    work: impl FnOnce(&AtomicU32, &AtomicBool) -> Result<PathBuf, String> + Send + 'static,
) -> Saving {
    let progress = Arc::new(AtomicU32::new(0));
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, result) = crossbeam_channel::bounded(1);
    {
        let (progress, cancel) = (progress.clone(), cancel.clone());
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let r = work(&progress, &cancel);
                let _ = tx.send(r);
                ctx.request_repaint();
            })
            .expect("spawn save thread");
    }
    Saving {
        progress,
        cancel,
        result,
        mode,
    }
}

fn run(
    job: &SaveJob,
    progress: &AtomicU32,
    cancel: &AtomicBool,
    ctx: &egui::Context,
) -> Result<PathBuf, String> {
    let planned = output_path(&job.src, Path::exists);
    let tmp = temp_path(&planned);
    let ext = planned
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    let format = muxer(&ext);
    let length = (job.end - job.start).max(0.001);
    let mut woke = Instant::now();
    let mut encode = |args: Vec<OsString>| {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(args);
        run_streaming(&mut cmd, cancel, |line| {
            if let Some(t) = parse_progress(line) {
                let f = (t / length).clamp(0.0, 1.0);
                progress.store((f * 1000.0) as u32, Ordering::Relaxed);
                if woke.elapsed() >= Duration::from_millis(100) {
                    woke = Instant::now();
                    ctx.request_repaint();
                }
            }
        })
    };
    let mic = |args: Vec<OsString>| {
        if job.drop_mic {
            without_mic(args)
        } else {
            args
        }
    };
    let result = match job.mode {
        SaveMode::Fast => encode(mic(fast_args(&job.src, job.start, job.end, &tmp, format))),
        SaveMode::Precise => {
            let best = best_encoder();
            let args = |e| mic(precise_args(&job.src, job.start, job.end, &tmp, format, e));
            match encode(args(best)) {
                // A hardware encoder that passed the probe can still refuse a stream
                // (size, pixel format): fall back to the software encoder.
                Err((RunError::Failed, _)) if best != Encoder::X264 => {
                    progress.store(0, Ordering::Relaxed);
                    encode(args(Encoder::X264))
                }
                r => r,
            }
        }
    };
    let finished = match result {
        Ok(()) if std::fs::metadata(&tmp).is_ok_and(|m| m.len() > 0) => {
            place(&tmp, || output_path(&job.src, Path::exists))
        }
        Ok(()) => Err("ffmpeg produced no output".to_owned()),
        Err((RunError::Cancelled, _)) => Err("Cancelled".to_owned()),
        Err((_, msg)) if msg.is_empty() => Err("ffmpeg failed (is it installed?)".to_owned()),
        Err((_, msg)) => Err(format!("ffmpeg failed: {msg}")),
    };
    if finished.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    finished
}

/// Moves the finished temporary file to the first free name from `name` without
/// ever replacing a file: a hard link fails if the name is taken. Volumes without
/// hard links fall back to a checked rename.
pub fn place(tmp: &Path, name: impl Fn() -> PathBuf) -> Result<PathBuf, String> {
    for _ in 0..100 {
        let out = name();
        match std::fs::hard_link(tmp, &out) {
            Ok(()) => {
                let _ = std::fs::remove_file(tmp);
                return Ok(out);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                if out.exists() {
                    continue;
                }
                return std::fs::rename(tmp, &out)
                    .map(|()| out)
                    .map_err(|e| format!("Could not save the file: {e}"));
            }
        }
    }
    Err("Could not find a free file name".to_owned())
}

/// Keyframe times of the first video stream, read from packet flags (no decoding).
/// Bookmark times of `src`: its chapter starts, without the "Start" chapter the
/// recorder puts before the first bookmark.
pub fn bookmarks(src: &Path, cancel: &AtomicBool) -> Vec<f64> {
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "chapter=start_time:chapter_tags=title",
    ])
    .args(["-of", "csv=p=0"])
    .arg(src);
    match run_cancellable(&mut cmd, Some(cancel)) {
        Ok(out) => parse_bookmarks(&String::from_utf8_lossy(&out)),
        Err(_) => Vec::new(),
    }
}

/// Parses ffprobe's `start_time,title` chapter lines.
fn parse_bookmarks(text: &str) -> Vec<f64> {
    let mut marks: Vec<f64> = text
        .lines()
        .filter_map(|line| {
            let (start, title) = line.trim().split_once(',').unwrap_or((line.trim(), ""));
            (title != "Start").then(|| start.parse().ok()).flatten()
        })
        .collect();
    marks.sort_by(f64::total_cmp);
    marks
}

pub fn keyframes(src: &Path, cancel: &AtomicBool) -> Vec<f64> {
    let mut cmd = Command::new("ffprobe");
    cmd.args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "packet=pts_time,flags", "-of", "csv=p=0"])
        .arg(src);
    match run_cancellable(&mut cmd, Some(cancel)) {
        Ok(out) => super::trim::parse_keyframes(&String::from_utf8_lossy(&out)),
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: Vec<OsString>) -> Vec<String> {
        args.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn bookmark_lines() {
        let text = "0.000000,Start\n2.500000,Bookmark 1\n10.000000,Bookmark 2\n";
        assert_eq!(parse_bookmarks(text), [2.5, 10.0]);
        // Chapters made elsewhere count too.
        assert_eq!(parse_bookmarks("0.000000,Intro\n"), [0.0]);
        assert!(parse_bookmarks("").is_empty());
    }

    #[test]
    fn names() {
        let src = Path::new("clips").join("Game").join("run 1.mp4");
        let dir = src.parent().unwrap();
        assert_eq!(output_path(&src, |_| false), dir.join("run 1 (cut).mp4"));
        let taken = [dir.join("run 1 (cut).mp4"), dir.join("run 1 (cut 2).mp4")];
        assert_eq!(
            output_path(&src, |p| taken.iter().any(|t| t == p)),
            dir.join("run 1 (cut 3).mp4")
        );
        // The source container is kept, so a stream copy always fits.
        let mkv = Path::new("a.b.mkv");
        assert_eq!(output_path(mkv, |_| false), Path::new("a.b (cut).mkv"));
        let out = dir.join("run 1 (cut).mp4");
        assert_eq!(
            temp_path(&out),
            dir.join(".run 1 (cut).mp4.replayrack-part")
        );
        assert!(!crate::model::is_video(&temp_path(&out)));
        assert_eq!(muxer("MKV"), "matroska");
        assert_eq!(muxer("mp4"), "mp4");
        assert_eq!(muxer("webm"), "webm");
    }

    #[test]
    fn fast_arguments() {
        let args = strings(fast_args(
            Path::new("in.mp4"),
            1.5,
            12.25,
            Path::new("out.part"),
            "mp4",
        ));
        assert_eq!(
            args,
            [
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-progress",
                "pipe:1",
                "-nostats",
                "-ss",
                "1.500",
                "-to",
                "12.250",
                "-i",
                "in.mp4",
                "-map",
                "0",
                "-map",
                "-0:d?",
                "-c",
                "copy",
                "-avoid_negative_ts",
                "make_zero",
                "-f",
                "mp4",
                "-y",
                "out.part"
            ]
        );
    }

    #[test]
    fn microphone_track_tags() {
        assert!(is_mic_tags("und,Microphone,Microphone\r\n"));
        assert!(!is_mic_tags("eng,English\n"));
        assert!(!is_mic_tags(""));
    }

    #[test]
    fn microphone_left_out() {
        let fast = strings(without_mic(fast_args(
            Path::new("in.mp4"),
            0.0,
            1.0,
            Path::new("o"),
            "mp4",
        )));
        assert!(
            fast.join(" ")
                .contains("-map 0 -map -0:d? -map -0:a:1? -c copy"),
            "{fast:?}"
        );
        let precise = strings(without_mic(precise_args(
            Path::new("in.mp4"),
            0.0,
            1.0,
            Path::new("o"),
            "mp4",
            Encoder::X264,
        )));
        assert!(
            precise.join(" ").contains("-map 0:a? -map -0:a:1? -c:v"),
            "{precise:?}"
        );
    }

    #[test]
    fn precise_arguments() {
        let args = strings(precise_args(
            Path::new("in.mkv"),
            0.0,
            3.0,
            Path::new("out.part"),
            "matroska",
            Encoder::X264,
        ));
        let tail = &args[13..];
        assert_eq!(
            tail,
            [
                "-map", "0:v:0", "-map", "0:a?", "-c:v", "libx264", "-preset", "veryfast", "-crf",
                "18", "-pix_fmt", "yuv420p", "-c:a", "copy", "-f", "matroska", "-y", "out.part"
            ]
        );
        let nvenc = strings(precise_args(
            Path::new("in.mp4"),
            0.0,
            3.0,
            Path::new("o"),
            "mp4",
            Encoder::Nvenc,
        ));
        assert!(nvenc.windows(2).any(|w| w == ["-c:v", "h264_nvenc"]));
        assert!(nvenc.windows(2).any(|w| w == ["-cq", "23"]));
    }

    #[test]
    fn progress_lines() {
        assert_eq!(parse_progress("out_time_us=1500000"), Some(1.5));
        assert_eq!(parse_progress("out_time_ms=2000000\n"), Some(2.0));
        assert_eq!(parse_progress("out_time_us=-5"), Some(0.0));
        assert_eq!(parse_progress("out_time_us=N/A"), None);
        assert_eq!(parse_progress("progress=end"), None);
        assert_eq!(parse_progress("frame=12"), None);
    }

    #[test]
    fn encoder_list() {
        let list = " V....D h264_nvenc           NVIDIA NVENC H.264 encoder\n \
                    V....D libx264              libx264 H.264\n \
                    V....D h264_amf             AMD AMF H.264 Encoder\n";
        let wanted = [Encoder::Nvenc, Encoder::Qsv, Encoder::Amf, Encoder::Vaapi];
        assert_eq!(
            listed_encoders(list, &wanted),
            [Encoder::Nvenc, Encoder::Amf]
        );
        assert!(listed_encoders("", &wanted).is_empty());
        let vaapi = strings(precise_args(
            Path::new("in.mp4"),
            0.0,
            3.0,
            Path::new("o"),
            "mp4",
            Encoder::Vaapi,
        ));
        assert_eq!(&vaapi[..2], ["-vaapi_device", "/dev/dri/renderD128"]);
        assert!(vaapi
            .windows(2)
            .any(|w| w == ["-vf", "format=nv12,hwupload"]));
        assert!(!vaapi.contains(&"-pix_fmt".to_owned()));
    }

    #[test]
    fn place_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("clip.mp4");
        std::fs::write(&src, b"source").unwrap();
        std::fs::write(dir.path().join("clip (cut).mp4"), b"older cut").unwrap();
        let tmp = temp_path(&dir.path().join("clip (cut 2).mp4"));
        std::fs::write(&tmp, b"new cut").unwrap();
        let out = place(&tmp, || output_path(&src, Path::exists)).unwrap();
        assert_eq!(out, dir.path().join("clip (cut 2).mp4"));
        assert_eq!(std::fs::read(&out).unwrap(), b"new cut");
        assert_eq!(
            std::fs::read(dir.path().join("clip (cut).mp4")).unwrap(),
            b"older cut"
        );
        assert_eq!(std::fs::read(&src).unwrap(), b"source");
        assert!(!tmp.exists());
    }

    /// Needs ffmpeg on `PATH` and `REPLAYRACK_TEST_MEDIA` pointing at a folder of
    /// clips. Saves a fast and a precise cut of the first clip into a temporary
    /// folder and prints the timings.
    #[test]
    #[ignore]
    fn real_cuts() {
        let media = std::env::var_os("REPLAYRACK_TEST_MEDIA").expect("set REPLAYRACK_TEST_MEDIA");
        let src = jwalk::WalkDir::new(media)
            .into_iter()
            .flatten()
            .map(|e| e.path())
            .find(|p| crate::model::is_video(p))
            .expect("a clip");
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join(format!(
            "source.{}",
            src.extension().unwrap().to_string_lossy()
        ));
        std::fs::copy(&src, &copy).unwrap();
        let cancel = AtomicBool::new(false);
        let t = Instant::now();
        let k = keyframes(&copy, &cancel);
        println!("{} keyframes in {:.1?}", k.len(), t.elapsed());
        let ctx = egui::Context::default();
        for mode in [SaveMode::Fast, SaveMode::Precise] {
            let t = Instant::now();
            let saving = save(
                SaveJob {
                    src: copy.clone(),
                    start: 2.0,
                    end: 5.0,
                    mode,
                    drop_mic: false,
                },
                ctx.clone(),
            );
            let out = loop {
                if let Some(r) = saving.poll() {
                    break r.unwrap();
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            println!(
                "{mode:?}: {:.1?}, {} KB, encoder {:?}",
                t.elapsed(),
                std::fs::metadata(&out).unwrap().len() / 1024,
                (mode == SaveMode::Precise).then(best_encoder)
            );
        }
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names.len(), 3, "{names:?}");
    }
}
