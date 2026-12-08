//! Windows Shell implementations.

use crate::media::meta::{hns_to_ms, Lookup};
use crate::media::thumbs::bgra_to_rgb;
use image::RgbImage;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows::core::PCWSTR;
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::Storage::EnhancedStorage::PKEY_Media_Duration;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToUInt64};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};
use windows::Win32::UI::Shell::PropertiesSystem::{
    IPropertyStore, SHGetPropertyStoreFromParsingName, GPS_DEFAULT,
};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_INCACHEONLY, SIIGBF_RESIZETOFIT,
    SIIGBF_THUMBNAILONLY,
};

/// Keeps COM initialised (MTA) for the lifetime of a worker thread.
pub struct ComGuard(bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Lowers the thread priority and joins the MTA.
pub fn init_thread() -> ComGuard {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        ComGuard(CoInitializeEx(None, COINIT_MULTITHREADED).is_ok())
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .map(|c| {
            if c == u16::from(b'/') {
                u16::from(b'\\')
            } else {
                c
            }
        })
        .chain(Some(0))
        .collect()
}

/// From the shell's media properties, or from ffprobe for files the shell cannot
/// read.
pub fn duration_ms(path: &Path) -> Option<u32> {
    shell_duration_ms(path).or_else(|| super::ffmpeg::duration_ms(path))
}

fn shell_duration_ms(path: &Path) -> Option<u32> {
    let path = wide(path);
    unsafe {
        let store: IPropertyStore =
            SHGetPropertyStoreFromParsingName(PCWSTR(path.as_ptr()), None, GPS_DEFAULT).ok()?;
        let mut value = store.GetValue(&PKEY_Media_Duration).ok()?;
        let hns = PropVariantToUInt64(&value);
        let _ = PropVariantClear(&mut value);
        hns_to_ms(hns.ok()?)
    }
}

/// Shell thumbnail fitted into `width` x `width`, or a frame from ffmpeg for
/// files the shell cannot decode (such as HEVC without Microsoft's extension).
pub fn thumbnail(path: &Path, width: u32, duration: Lookup) -> Option<RgbImage> {
    shell_thumbnail(path, width).or_else(|| super::ffmpeg::thumbnail(path, width, duration))
}

/// Tries the Explorer cache first, then lets the shell extract one. Never
/// returns a file-type icon.
fn shell_thumbnail(path: &Path, width: u32) -> Option<RgbImage> {
    let path = wide(path);
    let side = i32::try_from(width).ok()?;
    let size = SIZE { cx: side, cy: side };
    unsafe {
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None).ok()?;
        let flags = SIIGBF_RESIZETOFIT | SIIGBF_THUMBNAILONLY;
        let bitmap = factory
            .GetImage(size, flags | SIIGBF_INCACHEONLY)
            .or_else(|_| factory.GetImage(size, flags))
            .ok()?;
        let img = bitmap_to_rgb(bitmap);
        let _ = DeleteObject(bitmap.into());
        img
    }
}

unsafe fn bitmap_to_rgb(bitmap: HBITMAP) -> Option<RgbImage> {
    let mut bm = BITMAP::default();
    let len = size_of::<BITMAP>() as i32;
    if unsafe { GetObjectW(bitmap.into(), len, Some((&raw mut bm).cast())) } == 0 {
        return None;
    }
    let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
    if w <= 0 || h <= 0 {
        return None;
    }
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            // Negative height asks for top-down rows.
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bgra = vec![0u8; w as usize * h as usize * 4];
    let lines = unsafe {
        let dc = CreateCompatibleDC(None);
        let lines = GetDIBits(
            dc,
            bitmap,
            0,
            h as u32,
            Some(bgra.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteDC(dc);
        lines
    };
    if lines != h {
        return None;
    }
    bgra_to_rgb(w as u32, h as u32, &bgra)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::thumbs::{fit_width, save_webp, THUMB_WIDTH};
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn clips(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                clips(&path, out);
            } else if crate::model::is_video(&path) {
                out.push(path);
            }
        }
    }

    fn stats(name: &str, mut times: Vec<Duration>) {
        times.sort();
        let avg = times.iter().sum::<Duration>() / times.len() as u32;
        let p95 = times[(times.len() * 95).div_ceil(100) - 1];
        println!("{name}: n={} avg={avg:.2?} p95={p95:.2?}", times.len());
    }

    /// Run with `REPLAYRACK_TEST_MEDIA=<dir> cargo test --release -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn measure_test_media() {
        let Some(dir) = std::env::var_os("REPLAYRACK_TEST_MEDIA") else {
            return;
        };
        let mut files = Vec::new();
        clips(Path::new(&dir), &mut files);
        assert!(!files.is_empty());
        let _com = init_thread();
        let out = tempfile::tempdir().unwrap();

        // Warm-up pass so every clip is in the Explorer thumbnail cache.
        for f in &files {
            assert!(
                thumbnail(f, THUMB_WIDTH, Lookup::NotTried).is_some(),
                "no thumbnail"
            );
        }
        let (mut shell, mut full, mut meta) = (Vec::new(), Vec::new(), Vec::new());
        for (i, f) in files.iter().enumerate() {
            let t = Instant::now();
            let img = thumbnail(f, THUMB_WIDTH, Lookup::NotTried).unwrap();
            shell.push(t.elapsed());
            save_webp(
                &fit_width(img, THUMB_WIDTH),
                &out.path().join(format!("{i}.webp")),
            )
            .unwrap();
            full.push(t.elapsed());
            let t = Instant::now();
            assert!(duration_ms(f).is_some(), "no duration");
            meta.push(t.elapsed());
        }
        stats("shell thumbnail", shell);
        stats("thumbnail + webp", full);
        stats("duration", meta);

        let mut max_diff = 0i64;
        for f in files.iter().step_by(files.len().div_ceil(10)) {
            let ours = i64::from(duration_ms(f).unwrap());
            let probe = Command::new("ffprobe")
                .args(["-v", "error", "-show_entries", "format=duration"])
                .args(["-of", "default=noprint_wrappers=1:nokey=1"])
                .arg(f)
                .output()
                .unwrap();
            let theirs = i64::from(
                crate::media::meta::secs_to_ms(&String::from_utf8_lossy(&probe.stdout)).unwrap(),
            );
            println!(
                "duration shell={ours} ms ffprobe={theirs} ms diff={} ms",
                ours - theirs
            );
            max_diff = max_diff.max((ours - theirs).abs());
        }
        println!("max duration diff: {max_diff} ms");
    }
}

#[cfg(test)]
mod real {
    use super::*;

    /// An HEVC clip gets a thumbnail and a duration whether or not the shell can
    /// decode HEVC (it falls back to ffmpeg). `cargo test -- --ignored hevc_clip`
    #[test]
    #[ignore = "needs ffmpeg"]
    fn hevc_clip_has_thumbnail_and_duration() {
        let _com = init_thread();
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("hevc.mp4");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=640x360:r=30:d=4",
            ])
            .args(["-c:v", "libx265", "-tag:v", "hvc1"])
            .arg(&clip)
            .status()
            .unwrap();
        assert!(status.success());
        println!(
            "shell: thumbnail {}, duration {:?}",
            shell_thumbnail(&clip, 320).is_some(),
            shell_duration_ms(&clip)
        );
        // The fallback, as used where the shell cannot read HEVC.
        let img = crate::media::ffmpeg::thumbnail(&clip, 320, Lookup::NotTried).expect("ffmpeg");
        assert_eq!(img.width(), 320);
        let ms = crate::media::ffmpeg::duration_ms(&clip).expect("ffprobe");
        assert!((3900..=4100).contains(&ms), "{ms}");
        let img = thumbnail(&clip, 320, Lookup::NotTried).expect("thumbnail");
        assert_eq!(img.width(), 320);
        let ms = duration_ms(&clip).expect("duration");
        assert!((3900..=4100).contains(&ms), "{ms}");
    }
}
