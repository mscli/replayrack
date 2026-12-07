//! Thumbnail generation and the WebP cache.

use super::meta::Lookup;
use super::Job;
use image::codecs::webp::WebPEncoder;
use image::imageops::{self, FilterType};
use image::{ExtendedColorType, RgbImage};
use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Width of cached thumbnails in pixels.
pub const THUMB_WIDTH: u32 = 320;

/// 64-bit FNV-1a, stable across builds and platforms.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Cache key of a file version: changes whenever the path, size or mtime does.
pub fn cache_key(path: &Path, size: u64, mtime: i64) -> u64 {
    let mut bytes = path.as_os_str().as_encoded_bytes().to_vec();
    bytes.push(0);
    bytes.extend_from_slice(&size.to_le_bytes());
    bytes.extend_from_slice(&mtime.to_le_bytes());
    fnv1a64(&bytes)
}

pub fn cache_path(dir: &Path, job: &Job) -> PathBuf {
    dir.join(format!(
        "{:016x}.webp",
        cache_key(&job.path, job.size, job.mtime)
    ))
}

/// Returns the cached thumbnail, generating it first if needed.
pub fn thumbnail(dir: &Path, job: &Job, duration: Lookup) -> Option<PathBuf> {
    let out = cache_path(dir, job);
    if out.is_file() {
        return Some(out);
    }
    let img = super::platform::thumbnail(&job.path, THUMB_WIDTH, duration)?;
    save_webp(&fit_width(img, THUMB_WIDTH), &out).ok()?;
    Some(out)
}

/// Scales to `width`, keeping the aspect ratio.
pub fn fit_width(img: RgbImage, width: u32) -> RgbImage {
    if img.width() == width || img.width() == 0 {
        return img;
    }
    let height = (u64::from(img.height()) * u64::from(width) / u64::from(img.width())).max(1);
    imageops::resize(&img, width, height as u32, FilterType::Triangle)
}

/// Writes a lossless WebP atomically, so readers never see a partial file.
/// Losing a rename race to an identical file still counts as success.
pub fn save_webp(img: &RgbImage, out: &Path) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmp = out.with_extension(format!("{}-{n}.tmp", std::process::id()));
    let written = write_webp(img, &tmp).and_then(|()| fs::rename(&tmp, out));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
        if out.is_file() {
            return Ok(());
        }
    }
    written
}

fn write_webp(img: &RgbImage, path: &Path) -> io::Result<()> {
    let mut w = BufWriter::new(fs::File::create(path)?);
    WebPEncoder::new_lossless(&mut w)
        .encode(
            img.as_raw(),
            img.width(),
            img.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(io::Error::other)?;
    w.flush()
}

/// Converts top-down BGRA rows to RGB. Premultiplied pixels are kept as is,
/// which is the same as compositing them onto black.
pub fn bgra_to_rgb(width: u32, height: u32, bgra: &[u8]) -> Option<RgbImage> {
    let rgb = bgra
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[b, g, r, _]| [r, g, b])
        .collect();
    RgbImage::from_raw(width, height, rgb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv_reference_values() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn cache_key_is_stable_and_versioned() {
        let p = Path::new("/videos/Game/clip.mp4");
        assert_eq!(cache_key(p, 1000, 1_700_000_000), 0x5580_6de2_8c37_09d9);
        assert_ne!(
            cache_key(p, 1001, 1_700_000_000),
            cache_key(p, 1000, 1_700_000_000)
        );
        assert_ne!(
            cache_key(p, 1000, 1_700_000_001),
            cache_key(p, 1000, 1_700_000_000)
        );
        let job = Job {
            id: 1,
            path: p.into(),
            size: 1000,
            mtime: 1_700_000_000,
            need_meta: false,
            need_thumb: true,
        };
        assert_eq!(
            cache_path(Path::new("cache"), &job),
            Path::new("cache").join("55806de28c3709d9.webp")
        );
    }

    #[test]
    fn bgra_conversion_and_resize() {
        let img = bgra_to_rgb(2, 1, &[1, 2, 3, 255, 10, 20, 30, 0]).unwrap();
        assert_eq!(img.as_raw(), &[3, 2, 1, 30, 20, 10]);
        assert!(bgra_to_rgb(2, 2, &[0; 8]).is_none());
        let scaled = fit_width(RgbImage::new(640, 360), THUMB_WIDTH);
        assert_eq!(scaled.dimensions(), (320, 180));
    }

    #[test]
    fn webp_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("t.webp");
        let img = RgbImage::from_fn(320, 180, |x, y| image::Rgb([x as u8, y as u8, 7]));
        save_webp(&img, &out).unwrap();
        let back = image::open(&out).unwrap().to_rgb8();
        assert_eq!(back, img);
        save_webp(&img, &out).unwrap();
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names, ["t.webp"]);
    }
}
