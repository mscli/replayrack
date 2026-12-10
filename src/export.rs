//! Export for Discord: re-encodes a clip (or part of it) into an MP4 that fits an
//! upload limit, saved next to the source as `<name> (discord).mp4`. The source
//! is never written to.
//!
//! The bitrate follows from the limit and the length; the picture is scaled down
//! (and the frame rate capped) when the bitrate is too low for the source size to
//! look clean. If the result still comes out too large, it is encoded again at a
//! proportionally lower bitrate.

use crate::editor::cut::{self, Encoder, SaveMode, Saving};
use crate::media::process::{run_cancellable, run_streaming, RunError};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Discord's upload limits: free, Nitro Basic, Nitro.
pub const LIMITS: [(&str, u64); 3] = [
    ("10 MB", 10_000_000),
    ("50 MB", 50_000_000),
    ("500 MB", 500_000_000),
];

/// The part of the limit the streams may use; the rest covers the container and
/// the encoder's deviation from the target.
const HEADROOM: f64 = 0.92;
/// Bits per pixel below which H.264 at this speed turns visibly blocky.
const MIN_BPP: f64 = 0.035;
/// Heights to scale down to, largest first.
const HEIGHTS: [u32; 6] = [1440, 1080, 720, 540, 360, 240];
const MIN_VIDEO_KBPS: u32 = 150;
/// Clean even for 1440p60; short clips at large limits would ask encoders for
/// rates they refuse.
const MAX_VIDEO_KBPS: u32 = 50_000;

/// What is known about the source.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Source {
    /// Length of the part being exported, in seconds.
    pub seconds: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

/// How to encode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub video_kbps: u32,
    pub audio_kbps: u32,
    /// Scale to this height, keeping the aspect ratio.
    pub height: Option<u32>,
    /// Cap the frame rate.
    pub fps: Option<u32>,
}

/// The encoding that fits `src` into `limit` bytes, or why none does.
pub fn plan(src: &Source, limit: u64) -> Result<Plan, String> {
    let seconds = src.seconds.max(0.1);
    let total = (limit as f64 * 8.0 * HEADROOM / seconds / 1000.0) as u32;
    let audio_kbps = match total {
        2000.. => 160,
        800.. => 128,
        400.. => 96,
        _ => 64,
    };
    let video_kbps = total.saturating_sub(audio_kbps);
    if video_kbps < MIN_VIDEO_KBPS {
        return Err("Too long for this size; save a shorter cut in the editor first".into());
    }
    let video_kbps = video_kbps.min(MAX_VIDEO_KBPS);
    let src_fps = src.fps.round().max(1.0) as u32;
    let aspect = f64::from(src.width) / f64::from(src.height.max(1));
    let need = |height: u32, fps: u32| {
        let width = f64::from(height) * aspect;
        width * f64::from(height) * f64::from(fps) * MIN_BPP / 1000.0
    };
    let heights: Vec<u32> = std::iter::once(src.height)
        .chain(HEIGHTS.into_iter().filter(|&h| h < src.height))
        .collect();
    // Full frame rate up to 60 first; then 30 before going below 720 lines.
    let fps_steps: Vec<u32> =
        [src_fps.min(60), src_fps.min(30)]
            .into_iter()
            .fold(Vec::new(), |mut v, f| {
                if !v.contains(&f) {
                    v.push(f);
                }
                v
            });
    let mut choice = None;
    'search: for (i, &fps) in fps_steps.iter().enumerate() {
        let last = i + 1 == fps_steps.len();
        for &h in &heights {
            if !last && h < 720 && h < src.height {
                break;
            }
            if f64::from(video_kbps) >= need(h, fps) {
                choice = Some((h, fps));
                break 'search;
            }
        }
    }
    let (height, fps) = choice.unwrap_or((
        *heights.last().unwrap_or(&src.height),
        fps_steps[fps_steps.len() - 1],
    ));
    Ok(Plan {
        video_kbps,
        audio_kbps,
        height: (height != src.height).then_some(height),
        fps: (fps != src_fps).then_some(fps),
    })
}

/// `<stem> (discord).mp4` next to `src`, numbered if taken.
pub fn output_path(src: &Path, exists: impl Fn(&Path) -> bool) -> PathBuf {
    cut::labelled_path(src, "discord", "mp4", exists)
}

/// Video encoder options at a target bitrate, with a ceiling that keeps the
/// size close to the target.
fn encoder_args(encoder: Encoder, kbps: u32) -> Vec<String> {
    let rate = format!("{kbps}k");
    let max = format!("{}k", kbps * 3 / 2);
    let buf = format!("{}k", kbps * 2);
    let mut args: Vec<&str> = match encoder {
        Encoder::Nvenc => vec![
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p5",
            "-rc",
            "vbr",
            "-multipass",
            "fullres",
        ],
        Encoder::Qsv => vec!["-c:v", "h264_qsv", "-preset", "medium"],
        Encoder::Amf => vec!["-c:v", "h264_amf", "-quality", "quality", "-rc", "vbr_peak"],
        Encoder::Vaapi => vec!["-c:v", "h264_vaapi", "-rc_mode", "VBR"],
        Encoder::X264 => vec!["-c:v", "libx264", "-preset", "medium"],
    };
    args.extend(["-b:v", &rate, "-maxrate", &max, "-bufsize", &buf]);
    args.into_iter().map(str::to_owned).collect()
}

/// ffmpeg arguments for `start..end` of `src` encoded by `plan` into `out`.
/// With `mic`, the recorder's microphone track is mixed into the game sound.
pub fn args(
    src: &Path,
    start: f64,
    end: f64,
    plan: &Plan,
    encoder: Encoder,
    mic: bool,
    out: &Path,
) -> Vec<OsString> {
    let secs = |t: f64| format!("{:.3}", t.max(0.0));
    let mut args: Vec<OsString> = [
        "-nostdin",
        "-hide_banner",
        "-v",
        "error",
        "-progress",
        "pipe:1",
        "-nostats",
    ]
    .map(Into::into)
    .into();
    args.extend(encoder.device_args().iter().map(OsString::from));
    for a in ["-ss", &secs(start), "-to", &secs(end), "-i"] {
        args.push(a.into());
    }
    args.push(src.as_os_str().to_owned());
    // Discord plays the first audio track only.
    let audio: &[&str] = if mic {
        &[
            "-filter_complex",
            "[0:a:0][0:a:1]amix=inputs=2:normalize=0[a]",
            "-map",
            "[a]",
        ]
    } else {
        &["-map", "0:a:0?"]
    };
    for a in ["-map", "0:v:0"].iter().chain(audio) {
        args.push(a.into());
    }
    let mut filters = Vec::new();
    if let Some(h) = plan.height {
        filters.push(format!("scale=-2:{h}"));
    }
    if let Some(f) = plan.fps {
        filters.push(format!("fps={f}"));
    }
    // VA-API encodes frames uploaded to the GPU; the others take them as they are.
    let pix_fmt: &[&str] = if encoder == Encoder::Vaapi {
        filters.push("format=nv12,hwupload".into());
        &[]
    } else {
        &["-pix_fmt", "yuv420p"]
    };
    if !filters.is_empty() {
        args.push("-vf".into());
        args.push(filters.join(",").into());
    }
    for a in encoder_args(encoder, plan.video_kbps) {
        args.push(a.into());
    }
    let audio = format!("{}k", plan.audio_kbps);
    for a in pix_fmt.iter().copied().chain([
        "-c:a",
        "aac",
        "-b:a",
        &audio,
        "-ac",
        "2",
        "-movflags",
        "+faststart",
        "-f",
        "mp4",
        "-y",
    ]) {
        args.push(a.into());
    }
    args.push(out.as_os_str().to_owned());
    args
}

/// A clip, or part of it, to export.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportJob {
    pub src: PathBuf,
    /// `None` for the whole clip.
    pub range: Option<(f64, f64)>,
    pub limit: u64,
    /// Leaves out the recorder's microphone track instead of mixing it in.
    pub drop_mic: bool,
}

/// Starts exporting `job` on a new thread; `ctx` is woken when done.
pub fn start(job: ExportJob, ctx: egui::Context) -> Saving {
    let wake = ctx.clone();
    cut::spawn("export", SaveMode::Precise, ctx, move |progress, cancel| {
        run(&job, progress, cancel, &wake)
    })
}

fn run(
    job: &ExportJob,
    progress: &AtomicU32,
    cancel: &AtomicBool,
    ctx: &egui::Context,
) -> Result<PathBuf, String> {
    // Checked here so a locked or missing clip says why, not as an ffprobe error.
    std::fs::File::open(&job.src).map_err(|e| format!("Could not open the clip: {e}"))?;
    let info = probe(&job.src, cancel)?;
    let (start, end) = job.range.unwrap_or((0.0, info.seconds));
    let src = Source {
        seconds: (end - start).max(0.1),
        ..info
    };
    let mut plan = plan(&src, job.limit)?;
    let mic = !job.drop_mic && cut::has_mic_track(&job.src, cancel);
    // Numbered: two exports of one clip at once must not share a file.
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmp =
        cut::temp_path(&output_path(&job.src, Path::exists).with_extension(format!("{n}.mp4")));
    // Likewise a folder that cannot be written to (ffmpeg overwrites the file).
    std::fs::File::create(&tmp).map_err(|e| format!("Could not save next to the clip: {e}"))?;
    let result = (|| {
        let mut encoder = cut::best_encoder();
        // A first try, then up to two at a bitrate lowered by how far over it was.
        for attempt in 0..3 {
            progress.store(0, Ordering::Relaxed);
            let mut woke = std::time::Instant::now();
            let mut cmd = Command::new("ffmpeg");
            cmd.args(args(&job.src, start, end, &plan, encoder, mic, &tmp));
            let ran = run_streaming(&mut cmd, cancel, |line| {
                if let Some(t) = cut::parse_progress(line) {
                    let f = (t / src.seconds).clamp(0.0, 1.0);
                    progress.store((f * 1000.0) as u32, Ordering::Relaxed);
                    if woke.elapsed() >= std::time::Duration::from_millis(100) {
                        woke = std::time::Instant::now();
                        ctx.request_repaint();
                    }
                }
            });
            match ran {
                Ok(()) => {}
                // A hardware encoder can refuse a stream: use the software one.
                Err((RunError::Failed, _)) if encoder != Encoder::X264 => {
                    encoder = Encoder::X264;
                    continue;
                }
                Err((RunError::Cancelled, _)) => return Err("Cancelled".to_owned()),
                Err((_, msg)) if msg.is_empty() => {
                    return Err("ffmpeg failed (is it installed?)".to_owned())
                }
                Err((_, msg)) => return Err(format!("ffmpeg failed: {msg}")),
            }
            let size = std::fs::metadata(&tmp).map_or(0, |m| m.len());
            if size == 0 {
                return Err("ffmpeg produced no output".to_owned());
            }
            if size <= job.limit {
                return cut::place(&tmp, || output_path(&job.src, Path::exists));
            }
            if attempt < 2 {
                let scale = job.limit as f64 * 0.95 / size as f64;
                plan.video_kbps = ((f64::from(plan.video_kbps) * scale) as u32).max(MIN_VIDEO_KBPS);
            }
        }
        Err("Could not make it small enough; save a shorter cut in the editor first".to_owned())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Length, size and frame rate of the first video stream.
fn probe(src: &Path, cancel: &AtomicBool) -> Result<Source, String> {
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=width,height,avg_frame_rate:format=duration",
        "-of",
        "default=noprint_wrappers=1",
    ])
    .arg(src);
    let out = run_cancellable(&mut cmd, Some(cancel))
        .map_err(|_| "Could not read the clip (is ffprobe installed?)".to_owned())?;
    parse_probe(&String::from_utf8_lossy(&out)).ok_or_else(|| "Could not read the clip".to_owned())
}

/// Parses `key=value` lines from ffprobe.
fn parse_probe(text: &str) -> Option<Source> {
    let mut src = Source {
        seconds: 0.0,
        width: 0,
        height: 0,
        fps: 0.0,
    };
    for line in text.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        match key {
            "width" => src.width = value.parse().ok()?,
            "height" => src.height = value.parse().ok()?,
            "duration" => src.seconds = value.parse().unwrap_or(0.0),
            "avg_frame_rate" => {
                let (n, d) = value.split_once('/').unwrap_or((value, "1"));
                let (n, d): (f64, f64) = (n.parse().ok()?, d.parse().ok()?);
                src.fps = if d > 0.0 { n / d } else { 0.0 };
            }
            _ => {}
        }
    }
    if src.fps <= 0.0 {
        src.fps = 30.0;
    }
    (src.width > 0 && src.height > 0 && src.seconds > 0.0).then_some(src)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(seconds: f64, height: u32, fps: f64) -> Source {
        Source {
            seconds,
            width: height * 16 / 9,
            height,
            fps,
        }
    }

    #[test]
    fn short_clip_keeps_its_size() {
        // 20 s into 50 MB: about 18 Mbit/s, plenty for 1440p60.
        let p = plan(&src(20.0, 1440, 60.0), 50_000_000).unwrap();
        assert_eq!((p.height, p.fps), (None, None));
        assert_eq!(p.audio_kbps, 160);
        let total = f64::from(p.video_kbps + p.audio_kbps) * 1000.0 * 20.0 / 8.0;
        assert!(total <= 50_000_000.0 * HEADROOM + 1.0);
    }

    #[test]
    fn long_clip_scales_down() {
        // 60 s into 10 MB: about 1.2 Mbit/s for video.
        let p = plan(&src(60.0, 1440, 60.0), 10_000_000).unwrap();
        let h = p.height.unwrap();
        assert!(h < 1440, "{p:?}");
        assert!(p.video_kbps >= MIN_VIDEO_KBPS);
    }

    #[test]
    fn frame_rate_is_capped_at_60_and_lowered_before_small_sizes() {
        let p = plan(&src(10.0, 1080, 120.0), 500_000_000).unwrap();
        assert_eq!(p.fps, Some(60));
        // Too little for 720p60, enough for 720p30: 30 fps before 540 lines.
        let p = plan(&src(120.0, 1080, 60.0), 10_000_000).unwrap();
        assert_eq!(p.fps, Some(30), "{p:?}");
    }

    #[test]
    fn short_clip_bitrate_is_capped() {
        let p = plan(&src(2.0, 1080, 60.0), 500_000_000).unwrap();
        assert_eq!(p.video_kbps, MAX_VIDEO_KBPS);
    }

    #[test]
    fn far_too_long_is_refused() {
        assert!(plan(&src(3600.0, 1080, 60.0), 10_000_000).is_err());
    }

    #[test]
    fn names() {
        let out = output_path(Path::new("/c/G/clip.mkv"), |_| false);
        assert_eq!(out, Path::new("/c/G/clip (discord).mp4"));
        let taken = Path::new("/c/G/clip (discord).mp4").to_owned();
        let out = output_path(Path::new("/c/G/clip.mkv"), |p| p == taken);
        assert_eq!(out, Path::new("/c/G/clip (discord 2).mp4"));
    }

    #[test]
    fn probe_output() {
        let s = parse_probe("width=2560\nheight=1440\navg_frame_rate=60000/1001\nduration=30.5\n")
            .unwrap();
        assert_eq!((s.width, s.height), (2560, 1440));
        assert!((s.fps - 59.94).abs() < 0.01);
        assert!((s.seconds - 30.5).abs() < 1e-9);
        assert_eq!(parse_probe("width=0\nheight=0\n"), None);
    }

    #[test]
    fn arguments() {
        let p = Plan {
            video_kbps: 1000,
            audio_kbps: 96,
            height: Some(720),
            fps: Some(30),
        };
        let line = |mic| {
            args(
                Path::new("in.mkv"),
                1.0,
                5.0,
                &p,
                Encoder::X264,
                mic,
                Path::new("out"),
            )
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
        };
        let joined = line(false);
        assert!(joined.contains("-vf scale=-2:720,fps=30"), "{joined}");
        assert!(joined.contains("-b:v 1000k -maxrate 1500k"), "{joined}");
        assert!(joined.contains("-b:a 96k"), "{joined}");
        assert!(joined.contains("-map 0:a:0?"), "{joined}");
        let mixed = line(true);
        assert!(
            mixed.contains("amix=inputs=2:normalize=0[a] -map [a]"),
            "{mixed}"
        );
        assert!(!mixed.contains("0:a:0?"), "{mixed}");
    }
}

#[cfg(test)]
mod real {
    use super::*;

    /// A minute of 1080p60 noise (the hardest case for the size) into 10 MB, with
    /// the real ffmpeg. `cargo test -- --ignored export_fits`
    #[test]
    #[ignore = "needs ffmpeg; encodes for about a minute"]
    fn export_fits_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("noise.mkv");
        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=s=1920x1080:r=60:d=60,noise=alls=40:allf=t")
            .args(["-f", "lavfi", "-i", "sine=f=440:d=60"])
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-crf",
                "18",
                "-c:a",
                "aac",
            ])
            .arg(&src)
            .status()
            .unwrap();
        assert!(status.success());
        let job = ExportJob {
            src: src.clone(),
            range: None,
            limit: 10_000_000,
            drop_mic: false,
        };
        let saving = start(job, egui::Context::default());
        let result = loop {
            if let Some(r) = saving.poll() {
                break r;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        };
        let out = result.unwrap();
        let size = std::fs::metadata(&out).unwrap().len();
        let info = probe(&out, &AtomicBool::new(false)).unwrap();
        println!("{} bytes, {info:?}", size);
        assert!(size <= 10_000_000);
        assert!((info.seconds - 60.0).abs() < 1.0);
        assert_eq!(out, dir.path().join("noise (discord).mp4"));
    }

    /// A clip made by ffmpeg from a lavfi video source (and optional audio).
    fn make(path: &Path, video: &str, codec: &[&str], audio: bool) {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-v", "error", "-f", "lavfi", "-i", video]);
        if audio {
            cmd.args([
                "-f",
                "lavfi",
                "-i",
                "sine=f=440",
                "-shortest",
                "-c:a",
                "aac",
            ]);
        }
        assert!(cmd.args(codec).arg(path).status().unwrap().success());
    }

    fn export(src: &Path, range: Option<(f64, f64)>, limit: u64) -> Result<PathBuf, String> {
        let job = ExportJob {
            src: src.to_owned(),
            range,
            limit,
            drop_mic: false,
        };
        let saving = start(job, egui::Context::default());
        loop {
            if let Some(r) = saving.poll() {
                break r;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    const X264: [&str; 4] = ["-c:v", "libx264", "-preset", "ultrafast"];

    /// Odd sizes, no audio, a very short clip at the largest limit, an HEVC
    /// source and part of a clip. `cargo test -- --ignored export_edge`
    #[test]
    #[ignore = "needs ffmpeg"]
    fn export_edge_cases() {
        let dir = tempfile::tempdir().unwrap();
        let check = |out: &Path, limit: u64, seconds: f64| {
            let size = std::fs::metadata(out).unwrap().len();
            let info = probe(out, &AtomicBool::new(false)).unwrap();
            println!("{}: {size} bytes, {info:?}", out.display());
            assert!(size <= limit);
            assert!((info.seconds - seconds).abs() < 0.5, "{info:?}");
            info
        };

        let odd = dir.path().join("odd.mp4");
        make(
            &odd,
            "testsrc2=s=1001x601:r=30:d=4",
            &["-c:v", "libx264", "-pix_fmt", "yuv444p"],
            false,
        );
        let info = check(&export(&odd, None, 10_000_000).unwrap(), 10_000_000, 4.0);
        assert_eq!((info.width % 2, info.height % 2), (0, 0));

        let short = dir.path().join("short.mp4");
        make(&short, "testsrc2=s=1920x1080:r=60:d=2", &X264, true);
        check(
            &export(&short, None, 500_000_000).unwrap(),
            500_000_000,
            2.0,
        );

        let hevc = dir.path().join("hevc.mp4");
        make(
            &hevc,
            "testsrc2=s=1920x1080:r=60:d=4",
            &["-c:v", "libx265", "-preset", "ultrafast", "-tag:v", "hvc1"],
            true,
        );
        check(&export(&hevc, None, 10_000_000).unwrap(), 10_000_000, 4.0);

        let long = dir.path().join("long.mkv");
        make(&long, "testsrc2=s=1280x720:r=30:d=10", &X264, true);
        check(
            &export(&long, Some((2.0, 5.0)), 10_000_000).unwrap(),
            10_000_000,
            3.0,
        );
    }

    /// A replay with the microphone on its own track exports as one track with
    /// both: the game at 440 Hz, the microphone at 880 Hz.
    #[test]
    #[ignore = "needs ffmpeg"]
    fn export_mixes_the_microphone_in() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("mic.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=640x360:r=30:d=3",
            ])
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=f=440:d=3",
                "-f",
                "lavfi",
                "-i",
                "sine=f=880:d=3",
            ])
            .args([
                "-map", "0", "-map", "1", "-map", "2", "-c:v", "libx264", "-c:a", "aac",
            ])
            .args([
                "-metadata:s:a:1",
                "title=Microphone",
                "-metadata:s:a:1",
                "handler_name=Microphone",
            ])
            .arg(&src)
            .status()
            .unwrap();
        assert!(status.success());
        let out = export(&src, None, 10_000_000).unwrap();
        let tracks = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "a",
                "-show_entries",
                "stream=index",
                "-of",
                "csv=p=0",
            ])
            .arg(&out)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&tracks.stdout)
                .trim()
                .lines()
                .count(),
            1
        );
        let level = |out: &Path, f: u32| -> f64 {
            let o = Command::new("ffmpeg")
                .args(["-v", "info", "-i"])
                .arg(out)
                .args([
                    "-af",
                    &format!("bandpass=f={f}:w=50,volumedetect"),
                    "-f",
                    "null",
                    "-",
                ])
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stderr)
                .lines()
                .find_map(|l| l.split("mean_volume:").nth(1))
                .and_then(|v| v.trim().trim_end_matches(" dB").parse().ok())
                .unwrap_or(-91.0)
        };
        let (game, mic) = (level(&out, 440), level(&out, 880));
        println!("game {game} dB, microphone {mic} dB");
        assert!(game > -40.0 && mic > -40.0);

        // "Mic off" in the editor: the game only.
        let job = ExportJob {
            src: src.clone(),
            range: Some((0.5, 2.5)),
            limit: 10_000_000,
            drop_mic: true,
        };
        let saving = start(job, egui::Context::default());
        let out = loop {
            if let Some(r) = saving.poll() {
                break r.unwrap();
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        let (game, mic) = (level(&out, 440), level(&out, 880));
        println!("without the microphone: game {game} dB, microphone {mic} dB");
        assert!(game > -40.0 && mic < -60.0);
        let info = probe(&out, &AtomicBool::new(false)).unwrap();
        assert!((info.seconds - 2.0).abs() < 0.3, "{info:?}");
    }

    /// A clip another program has locked, and a folder that cannot be written
    /// to: a plain reason, and nothing left behind.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs ffmpeg"]
    fn export_failures_say_why() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("clip.mp4");
        make(&src, "testsrc2=s=640x360:r=30:d=3", &X264, false);
        {
            let _lock = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&src)
                .unwrap();
            let e = export(&src, None, 10_000_000).unwrap_err();
            assert!(e.starts_with("Could not open the clip"), "{e}");
        }
        let acl = |args: &[&str]| Command::new("icacls").arg(dir.path()).args(args).output();
        assert!(acl(&["/deny", "*S-1-1-0:(W,AD)"]).unwrap().status.success());
        let e = export(&src, None, 10_000_000).unwrap_err();
        let _ = acl(&["/remove:d", "*S-1-1-0"]);
        assert!(e.starts_with("Could not save next to the clip"), "{e}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Two exports of one clip at once each make a whole file of their own.
    #[test]
    #[ignore = "needs ffmpeg"]
    fn export_twice_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("clip.mp4");
        make(&src, "testsrc2=s=1280x720:r=30:d=6", &X264, true);
        let jobs: Vec<Saving> = [10_000_000, 50_000_000]
            .into_iter()
            .map(|limit| {
                let job = ExportJob {
                    src: src.clone(),
                    range: None,
                    limit,
                    drop_mic: false,
                };
                start(job, egui::Context::default())
            })
            .collect();
        let mut outs = Vec::new();
        for saving in &jobs {
            loop {
                if let Some(r) = saving.poll() {
                    outs.push(r.unwrap());
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        outs.sort();
        assert_eq!(
            outs,
            [
                dir.path().join("clip (discord 2).mp4"),
                dir.path().join("clip (discord).mp4")
            ]
        );
        for out in &outs {
            let info = probe(out, &AtomicBool::new(false)).unwrap();
            assert!((info.seconds - 6.0).abs() < 0.5, "{info:?}");
        }
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with("replayrack-part"))
            .collect();
        assert!(left.is_empty());
    }
}
