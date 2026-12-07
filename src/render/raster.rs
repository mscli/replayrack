//! Pixel-level routines: textures, sampling, blending and span filling.
//!
//! All colour math happens in gamma space on premultiplied sRGBA, like egui's
//! OpenGL painter: `out = src + dst * (1 - src_alpha)`, with the vertex colour
//! multiplied by the texel per channel. The target holds `0x00RRGGBB` pixels;
//! texels are `0xAARRGGBB`, so an opaque texel is copied with one mask.
//!
//! The hot loops (`over`, `copy_opaque`, `coverage_span`, `fill_span`) work on
//! whole packed pixels, two channels per multiply, without per-pixel branches, so
//! the compiler vectorizes them.

use egui::{Color32, TextureFilter, TextureOptions};

/// A texture in premultiplied sRGBA, row by row.
pub struct Texture {
    pub width: usize,
    pub height: usize,
    /// `0xAARRGGBB` per texel.
    pub texels: Vec<u32>,
    pub linear: bool,
    /// Every texel has alpha 255.
    pub opaque: bool,
    /// Every texel is premultiplied white (`r = g = b = a`), as in the font atlas.
    pub coverage: bool,
}

/// `Color32` (premultiplied RGBA) as an `0xAARRGGBB` word.
#[inline]
pub fn word(c: Color32) -> u32 {
    let [r, g, b, a] = c.to_array();
    u32::from_be_bytes([a, r, g, b])
}

#[inline]
fn is_coverage(t: u32) -> bool {
    t == (t >> 24) * 0x0101_0101
}

impl Texture {
    pub fn new(width: usize, height: usize, pixels: &[Color32], options: TextureOptions) -> Self {
        let texels: Vec<u32> = pixels.iter().map(|&c| word(c)).collect();
        Self {
            width,
            height,
            opaque: texels.iter().all(|&t| t >> 24 == 255),
            coverage: texels.iter().all(|&t| is_coverage(t)),
            texels,
            linear: options.magnification == TextureFilter::Linear
                || options.minification == TextureFilter::Linear,
        }
    }

    /// Bytes held by the texels.
    pub fn bytes(&self) -> usize {
        self.texels.len() * 4
    }

    /// Copies `pixels` (`w` wide) into the texture at `x`, `y`.
    pub fn update(&mut self, x: usize, y: usize, w: usize, pixels: &[Color32]) {
        let n = w.min(self.width.saturating_sub(x));
        for (row, src) in pixels.chunks_exact(w.max(1)).enumerate() {
            if y + row >= self.height {
                break;
            }
            let dst = (y + row) * self.width + x;
            for (d, &s) in self.texels[dst..dst + n].iter_mut().zip(src) {
                *d = word(s);
                self.opaque &= *d >> 24 == 255;
                self.coverage &= is_coverage(*d);
            }
        }
    }

    /// Samples at normalized coordinates, clamping to the edge.
    #[inline]
    pub fn sample(&self, u: f32, v: f32) -> [u32; 4] {
        let max_x = self.width as i32 - 1;
        let max_y = self.height as i32 - 1;
        if !self.linear {
            let x = ((u * self.width as f32) as i32).clamp(0, max_x) as usize;
            let y = ((v * self.height as f32) as i32).clamp(0, max_y) as usize;
            return unword(self.texels[y * self.width + x]);
        }
        let fx = ((u * self.width as f32 - 0.5) * 256.0) as i32;
        let fy = ((v * self.height as f32 - 0.5) * 256.0) as i32;
        let (x0, y0) = (fx >> 8, fy >> 8);
        let xa = x0.clamp(0, max_x) as usize;
        let xb = (x0 + 1).clamp(0, max_x) as usize;
        let ya = y0.clamp(0, max_y) as usize * self.width;
        let yb = (y0 + 1).clamp(0, max_y) as usize * self.width;
        let t = &self.texels;
        let ax = (fx & 255) as u32;
        let top = lerp(t[ya + xa], t[ya + xb], ax);
        let bottom = lerp(t[yb + xa], t[yb + xb], ax);
        unword(lerp(top, bottom, (fy & 255) as u32))
    }

    /// Row `y` of the texture.
    #[inline]
    pub fn row(&self, y: usize) -> &[u32] {
        &self.texels[y * self.width..(y + 1) * self.width]
    }
}

/// Channels `[r, g, b, a]` of a `Color32`.
#[inline]
pub fn unpack(c: Color32) -> [u32; 4] {
    [c[0] as u32, c[1] as u32, c[2] as u32, c[3] as u32]
}

/// Channels `[r, g, b, a]` of an `0xAARRGGBB` texel.
#[inline]
pub fn unword(t: u32) -> [u32; 4] {
    [(t >> 16) & 0xFF, (t >> 8) & 0xFF, t & 0xFF, t >> 24]
}

/// Interpolates two packed 4x8-bit pixels by `w / 256`, two channels per multiply.
#[inline]
pub fn lerp(p: u32, q: u32, w: u32) -> u32 {
    let iw = 256 - w;
    let rb = (((p & 0x00FF_00FF) * iw + (q & 0x00FF_00FF) * w) >> 8) & 0x00FF_00FF;
    let ag = (((p >> 8) & 0x00FF_00FF) * iw + ((q >> 8) & 0x00FF_00FF) * w) & 0xFF00_FF00;
    rb | ag
}

/// `a * b / 255`, rounded.
#[inline]
pub fn mul255(a: u32, b: u32) -> u32 {
    let t = a * b + 128;
    (t + (t >> 8)) >> 8
}

/// Both 8-bit channels of `x & 0x00FF00FF` times `k / 255`, rounded.
#[inline]
fn mul255_rb(x: u32, k: u32) -> u32 {
    let t = (x & 0x00FF_00FF) * k + 0x0080_0080;
    ((t + ((t >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF
}

/// The green channel of `x` times `k / 255`, rounded, in place.
#[inline]
fn mul255_g(x: u32, k: u32) -> u32 {
    let t = (x & 0x0000_FF00) * k + 0x0000_8000;
    ((t + ((t >> 8) & 0x0000_FF00)) >> 8) & 0x0000_FF00
}

#[inline]
pub fn modulate(c: [u32; 4], t: [u32; 4]) -> [u32; 4] {
    [
        mul255(c[0], t[0]),
        mul255(c[1], t[1]),
        mul255(c[2], t[2]),
        mul255(c[3], t[3]),
    ]
}

/// Saturating `0x00RRGGBB` of channels `[r, g, b, _]`.
#[inline]
pub fn pack(c: [u32; 4]) -> u32 {
    (c[0].min(255) << 16) | (c[1].min(255) << 8) | c[2].min(255)
}

/// `0xAARRGGBB` of channels `[r, g, b, a]`, each at most 255.
#[inline]
pub fn pack_argb(c: [u32; 4]) -> u32 {
    (c[3] << 24) | (c[0] << 16) | (c[1] << 8) | c[2]
}

/// Whether `[r, g, b, a]` is a valid premultiplied colour (no channel above alpha),
/// so `over` cannot overflow.
#[inline]
pub fn valid(c: [u32; 4]) -> bool {
    c[0] <= c[3] && c[1] <= c[3] && c[2] <= c[3] && c[3] <= 255
}

/// Premultiplied `0xAARRGGBB` `s` over the `0RGB` pixel `d`. `s` must be valid
/// premultiplied (see `valid`).
#[inline]
pub fn over(d: u32, s: u32) -> u32 {
    let inv = 255 - (s >> 24);
    (s & 0x00FF_FFFF) + mul255_rb(d, inv) + mul255_g(d, inv)
}

/// Blends premultiplied `src` over the `0RGB` pixel `dst`, saturating (egui uses
/// alpha-0 colours for additive blending).
#[inline]
pub fn blend(dst: &mut u32, src: [u32; 4]) {
    if valid(src) {
        *dst = over(*dst, pack_argb(src));
        return;
    }
    let inv = 255u32.saturating_sub(src[3]);
    let d = *dst;
    let r = src[0] + mul255((d >> 16) & 255, inv);
    let g = src[1] + mul255((d >> 8) & 255, inv);
    let b = src[2] + mul255(d & 255, inv);
    *dst = pack([r, g, b, 0]);
}

/// Fills `row` with the premultiplied constant colour `c`.
#[inline]
pub fn fill_span(row: &mut [u32], c: [u32; 4]) {
    if c[3] >= 255 {
        row.fill(pack(c));
    } else if valid(c) {
        if c == [0; 4] {
            return;
        }
        over_const(row, pack_argb(c));
    } else if c[3] == 0 && c[..3].iter().all(|&v| v <= 255) {
        // Additive colour (egui uses these for faint backgrounds).
        let s = pack(c);
        for d in row {
            *d = add_sat(*d, s);
        }
    } else {
        for d in row {
            blend(d, c);
        }
    }
}

/// Per-byte saturating addition of two `0RGB` pixels, without branches.
#[inline]
pub fn add_sat(d: u32, s: u32) -> u32 {
    let low = (d & 0x7F7F_7F7F) + (s & 0x7F7F_7F7F);
    let sum = low ^ ((d ^ s) & 0x8080_8080);
    let carry = ((d & s) | ((d | s) & !sum)) & 0x8080_8080;
    sum | ((carry >> 7) * 0xFF)
}

/// Copies opaque texels to the target.
#[inline]
pub fn copy_opaque(row: &mut [u32], texels: &[u32]) {
    for (d, &s) in row.iter_mut().zip(texels) {
        *d = s & 0x00FF_FFFF;
    }
}

/// Defines a span function compiled twice: for the baseline target and with AVX2,
/// chosen at run time. The packed multiplies need 32-bit lanes, which the x86-64
/// baseline (SSE2) cannot multiply in vectors.
macro_rules! wide {
    ($(#[$m:meta])* fn $name:ident($($arg:ident: $ty:ty),*) $body:block) => {
        $(#[$m])*
        #[inline]
        pub fn $name($($arg: $ty),*) {
            #[cfg(target_arch = "x86_64")]
            {
                #[target_feature(enable = "avx2")]
                fn avx2($($arg: $ty),*) $body
                if std::arch::is_x86_feature_detected!("avx2") {
                    // SAFETY: the CPU supports AVX2.
                    return unsafe { avx2($($arg),*) };
                }
            }
            $body
        }
    };
}

wide! {
    /// Blends the valid premultiplied `0xAARRGGBB` colour `s` over every pixel.
    fn over_const(row: &mut [u32], s: u32) {
        for d in row {
            *d = over(*d, s);
        }
    }
}

wide! {
    /// Blends texels of a coverage texture (premultiplied white, e.g. glyphs) tinted
    /// by the valid premultiplied `0xAARRGGBB` colour `c`.
    fn coverage_span(row: &mut [u32], texels: &[u32], c: u32) {
        let c_ag = c >> 8;
        for (d, &t) in row.iter_mut().zip(texels) {
            let k = t >> 24;
            let rb = mul255_rb(c, k);
            let ag = mul255_rb(c_ag, k);
            let inv = 255 - (ag >> 16);
            *d = rb + ((ag & 0xFF) << 8) + mul255_rb(*d, inv) + mul255_g(*d, inv);
        }
    }
}

/// Blends texels modulated by the colour `c` (`[r, g, b, a]`), saturating.
#[inline]
pub fn tinted_span(row: &mut [u32], texels: &[u32], c: [u32; 4]) {
    for (d, &t) in row.iter_mut().zip(texels) {
        blend(d, modulate(c, unword(t)));
    }
}

/// Clamps an interpolated channel to 0..=255.
#[inline]
pub fn chan(v: f32) -> u32 {
    v.clamp(0.0, 255.0) as u32
}

/// Texel `u` coordinate scale: 16.16 fixed point.
const ONE: i32 = 1 << 16;

/// If stepping `fx` (16.16 texel position of the first pixel centre, minus half a
/// texel) by `dfx` per pixel over `n` pixels lands on texel centres one per pixel
/// and stays inside `0..width`, returns the first texel column.
#[inline]
pub fn aligned_start(fx: i32, dfx: i32, n: usize, width: usize) -> Option<usize> {
    // Allow 1/64 texel of error at the start and 1/16 over the span.
    let drift = (dfx - ONE).abs() as i64 * n as i64;
    let start = (fx + ONE / 2) >> 16;
    let off = fx - (start << 16);
    (off.abs() <= ONE / 64 && drift <= (ONE / 16) as i64 && start >= 0)
        .then_some(start as usize)
        .filter(|&s| s + n <= width)
}

/// Fills `row` with texture samples along a horizontal line: `u` at the first pixel
/// centre, stepping `du` per pixel, at a constant `v`; modulated by `color`.
///
/// Texel positions are stepped in 16.16 fixed point. When pixels map one to one
/// onto texel centres the texels are used directly (a row copy for opaque images,
/// coverage blending for glyphs); otherwise they are sampled bilinearly.
#[inline]
pub fn tex_span(
    row: &mut [u32],
    tex: &Texture,
    (u, du, v): (f32, f32, f32),
    color: [u32; 4],
    scratch: &mut Vec<u32>,
) {
    if row.is_empty() {
        return;
    }
    let (tw, th) = (tex.width as f32, tex.height as f32);
    let max_x = tex.width as i32 - 1;
    let max_y = tex.height as i32 - 1;
    let mut fx = ((u * tw - 0.5) * 65_536.0) as i32;
    let dfx = (du * tw * 65_536.0) as i32;
    let fy = ((v * th - 0.5) * 256.0) as i32;
    if tex.linear && (fy & 255 <= 4 || fy & 255 >= 252) {
        let y = (fy + 128) >> 8;
        if (0..=max_y).contains(&y) {
            if let Some(x) = aligned_start(fx, dfx, row.len(), tex.width) {
                let texels = &tex.row(y as usize)[x..x + row.len()];
                direct_span(row, texels, tex, color);
                return;
            }
        }
    }
    let white = color == [255; 4];
    let put = |d: &mut u32, t: u32| {
        if white {
            if tex.opaque {
                *d = t & 0x00FF_FFFF;
            } else {
                blend(d, unword(t));
            }
        } else {
            blend(d, modulate(color, unword(t)));
        }
    };
    if !tex.linear {
        let y = ((v * th) as i32).clamp(0, max_y) as usize;
        let line = tex.row(y);
        let mut fx = (u * tw * 65_536.0) as i32;
        for d in row {
            put(d, line[(fx >> 16).clamp(0, max_x) as usize]);
            fx += dfx;
        }
        return;
    }
    let ay = (fy & 255) as u32;
    let ya = (fy >> 8).clamp(0, max_y) as usize;
    let yb = ((fy >> 8) + 1).clamp(0, max_y) as usize;
    let (la, lb) = (tex.row(ya), tex.row(yb));
    // Vertical pass over the texel columns the span touches (contiguous, so it
    // vectorizes), then one horizontal interpolation per pixel.
    let last = fx + dfx * (row.len() as i32 - 1);
    let lo = ((fx.min(last) >> 16).clamp(0, max_x)) as usize;
    let hi = (((fx.max(last) >> 16) + 1).clamp(0, max_x)) as usize;
    scratch.clear();
    if ay == 0 {
        scratch.extend_from_slice(&la[lo..=hi]);
    } else {
        scratch.extend(
            la[lo..=hi]
                .iter()
                .zip(&lb[lo..=hi])
                .map(|(&a, &b)| lerp(a, b, ay)),
        );
    }
    let line = &scratch[..];
    let (lo_i, max_i) = (lo as i32, (hi - lo) as i32);
    let sample = |fx: i32| {
        let ax = ((fx >> 8) & 255) as u32;
        let x0 = (fx >> 16) - lo_i;
        let xa = x0.clamp(0, max_i) as usize;
        let xb = (x0 + 1).clamp(0, max_i) as usize;
        lerp(line[xa], line[xb], ax)
    };
    if white && tex.opaque {
        for d in row {
            *d = sample(fx) & 0x00FF_FFFF;
            fx += dfx;
        }
    } else {
        for d in row {
            put(d, sample(fx));
            fx += dfx;
        }
    }
}

/// Draws texels that map one to one onto `row`, modulated by `color`.
#[inline]
pub fn direct_span(row: &mut [u32], texels: &[u32], tex: &Texture, color: [u32; 4]) {
    let white = color == [255; 4];
    if white && tex.opaque {
        copy_opaque(row, texels);
    } else if tex.coverage && valid(color) {
        coverage_span(row, texels, pack_argb(color));
    } else {
        tinted_span(row, texels, color);
    }
}
