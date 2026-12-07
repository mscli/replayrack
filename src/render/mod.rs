//! Software renderer for egui output: the window is drawn by the CPU and presented
//! through the OS compositor, with no GPU API.
//!
//! ```text
//! let mut renderer = Renderer::default();
//! let prims = ctx.tessellate(output.shapes, ppp);
//! renderer.paint(&mut pixels, width, height, ppp, clear, &prims, output.textures_delta, reuse);
//! renderer.damage()                     // rows that changed, for a partial present
//! ```
//!
//! Meshes are first converted into pixel-space operations:
//!
//! - `Rect`: two triangles forming an axis-aligned rectangle with one colour and
//!   per-axis UVs (glyphs, plain rectangles, images), filled span by span.
//! - `Poly`: a fan of one-colour triangles forming a convex polygon with one affine
//!   UV mapping (the inside of rounded rectangles, circles, rounded thumbnails),
//!   filled with one span per row.
//! - `Tri`: anything else (mostly the anti-aliasing feather strips), rasterized row
//!   by row with interpolated colour and UV.
//!
//! Span bounds come straight from the edge functions, so no pixel outside a shape is
//! visited. The frame is then split into horizontal bands, each replaying the
//! operations that touch it, in order. A band starts at its last opaque full-width
//! rectangle (usually a panel background), so covered work is skipped. Each band has
//! a hash of its operations and the versions of the textures they use; with `reuse`
//! (the target still holds the previous frame), bands whose hash is unchanged are not
//! drawn again. Frames are drawn on the calling thread, which costs the least CPU
//! time in total; only frames predicted to be slow (large windows on slower CPUs)
//! are split across a small pool of threads that sleep when idle.
//!
//! Textures whose pixels map one to one onto texel centres (pre-scaled thumbnails,
//! glyphs) are drawn without filtering: opaque images as row copies, glyphs by
//! coverage blending.
//!
//! Pixel centres are sampled at `+0.5`; left and top edges are inclusive and right
//! and bottom edges exclusive. Edge functions are evaluated relative to the edge's
//! smaller endpoint, so shapes sharing an edge compute exactly negated values and
//! never blend a pixel twice or leave a gap.

pub mod bench;
mod pool;
pub(crate) mod raster;
pub mod runner;

use egui::epaint::{ClippedPrimitive, ImageData, ImageDelta, Mesh, Primitive, Vertex};
use egui::{Color32, Rect as ERect, TextureId, TexturesDelta};
use raster::Texture;
use raster::{aligned_start, blend, chan, direct_span, fill_span, modulate, tex_span, unpack};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Mutex;

/// A frame predicted to take longer than this on one thread is split across the
/// pool (half a 60 Hz frame).
const POOL_ABOVE: std::time::Duration = std::time::Duration::from_millis(8);

/// Rows per parallel band.
const BAND: usize = 32;

/// Pixel-space clip rectangle: `x0..x1`, `y0..y1`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Clip {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl Clip {
    fn is_empty(&self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }
}

/// An edge function `a * (x - ox) + b * (y - oy)`, inside when >= 0, as
/// `[a, b, ox, oy, 1 / a, y_min, y_max]` (the last two: the edge's vertical extent).
type Edge = [f32; 7];
/// An attribute plane `f(x, y) = f0 + dx * x + dy * y` as `[f0, dx, dy]`.
type Plane = [f32; 3];

#[derive(Clone, Copy, Debug)]
enum Op {
    /// Axis-aligned pixel rectangle (already clipped) with a constant colour.
    Rect {
        clip: Clip,
        color: [u32; 4],
        /// Texture slot and `[u0, du, v0, dv]`: `u = u0 + du * px` at pixel centres.
        tex: Option<(u32, [f32; 4])>,
    },
    /// Convex polygon with a constant colour; `edges` index `Renderer::edges`.
    Poly {
        clip: Clip,
        edges: (u32, u32),
        color: [u32; 4],
        /// Texture slot and the u and v planes.
        tex: Option<(u32, [Plane; 2])>,
    },
    Tri(Tri),
    /// Sets the area to black without blending (`Primitive::Clear`).
    Clear(Clip),
}

impl Op {
    fn rows(&self) -> (i32, i32) {
        match self {
            Op::Rect { clip, .. } | Op::Poly { clip, .. } | Op::Clear(clip) => (clip.y0, clip.y1),
            Op::Tri(t) => (t.clip.y0, t.clip.y1),
        }
    }

    /// A hash of what the op draws: geometry, colour, and the identity and version
    /// of any texture it samples.
    fn hash(&self, edges: &[Edge], slots: &[u64]) -> u64 {
        let mut h = Fx(0);
        let clip = |h: &mut Fx, c: &Clip| {
            for v in [c.x0, c.y0, c.x1, c.y1] {
                h.write_u32(v as u32);
            }
        };
        let floats = |h: &mut Fx, v: &[f32]| v.iter().for_each(|f| h.write_u32(f.to_bits()));
        let color = |h: &mut Fx, c: &[u32; 4]| h.write_u32(raster::pack_argb(c.map(|v| v & 255)));
        match self {
            Op::Rect {
                clip: c,
                color: col,
                tex,
            } => {
                h.write_u32(1);
                clip(&mut h, c);
                color(&mut h, col);
                if let Some((slot, map)) = tex {
                    h.write_u64(slots[*slot as usize]);
                    floats(&mut h, map);
                }
            }
            Op::Poly {
                clip: c,
                edges: (start, n),
                color: col,
                tex,
            } => {
                h.write_u32(2);
                clip(&mut h, c);
                color(&mut h, col);
                for e in &edges[*start as usize..(*start + *n) as usize] {
                    floats(&mut h, e);
                }
                if let Some((slot, planes)) = tex {
                    h.write_u64(slots[*slot as usize]);
                    floats(&mut h, planes.as_flattened());
                }
            }
            Op::Tri(t) => {
                h.write_u32(3);
                clip(&mut h, &t.clip);
                floats(&mut h, t.edges.as_flattened());
                floats(&mut h, t.planes.as_flattened());
                if let Some(slot) = t.tex {
                    h.write_u64(slots[slot as usize]);
                }
            }
            Op::Clear(c) => {
                h.write_u32(4);
                clip(&mut h, c);
            }
        }
        h.0
    }

    /// Whether the op paints every pixel of rows `y0..y1` opaquely, without reading
    /// what is below.
    fn covers(&self, width: i32, y0: i32, y1: i32) -> bool {
        let full = |c: &Clip| c.x0 <= 0 && c.x1 >= width && c.y0 <= y0 && c.y1 >= y1;
        match self {
            Op::Rect {
                clip,
                color,
                tex: None,
            } => color[3] >= 255 && full(clip),
            Op::Clear(clip) => full(clip),
            _ => false,
        }
    }
}

/// Writes everything that determines a frame's pixels (apart from texture contents)
/// into `out` as words, so two frames compare with one slice comparison.
fn signature(
    out: &mut Vec<u32>,
    (width, height, ppp, clear): (usize, usize, u32, [u8; 4]),
    primitives: &[ClippedPrimitive],
) {
    out.clear();
    out.extend([width as u32, height as u32, ppp, u32::from_le_bytes(clear)]);
    let rect = |out: &mut Vec<u32>, r: &ERect| {
        out.extend([r.min.x, r.min.y, r.max.x, r.max.y].map(f32::to_bits));
    };
    for prim in primitives {
        rect(out, &prim.clip_rect);
        match &prim.primitive {
            Primitive::Mesh(mesh) => {
                let mut h = Fx(0);
                mesh.texture_id.hash(&mut h);
                out.extend([1, h.0 as u32, (h.0 >> 32) as u32]);
                out.push(mesh.vertices.len() as u32);
                for v in &mesh.vertices {
                    out.extend([v.pos.x, v.pos.y, v.uv.x, v.uv.y].map(f32::to_bits));
                    out.push(u32::from_le_bytes(v.color.to_array()));
                }
                out.push(mesh.indices.len() as u32);
                out.extend_from_slice(&mesh.indices);
            }
            Primitive::Clear(r) => {
                out.push(2);
                rect(out, r);
            }
            Primitive::Callback(_) => out.push(3),
        }
    }
}

/// A small, fast, non-cryptographic hasher (the multiply-rotate scheme of FxHash),
/// for detecting changed bands.
struct Fx(u64);

impl Hasher for Fx {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(b as u64);
        }
    }

    fn write_u32(&mut self, v: u32) {
        self.write_u64(v as u64);
    }

    fn write_u64(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

/// A triangle in pixels with interpolated colour and UV.
#[derive(Clone, Copy, Debug)]
struct Tri {
    /// Clip rectangle intersected with the triangle's pixel bounds.
    clip: Clip,
    edges: [Edge; 3],
    /// Planes for r, g, b, a, u, v.
    planes: [Plane; 6],
    /// `None`: untextured (colour only). Constant texels are folded into the colour.
    tex: Option<u32>,
}

/// A texture and a counter bumped whenever its texels change.
struct Slot {
    texture: Texture,
    version: u64,
}

/// The software renderer: owns textures, per-frame scratch buffers and the threads.
pub struct Renderer {
    textures: HashMap<TextureId, Slot>,
    versions: u64,
    ops: Vec<Op>,
    edges: Vec<Edge>,
    bins: Vec<Vec<u32>>,
    /// Texture slots used this frame (index into this from `Op`).
    slots: Vec<TextureId>,
    /// Per-op hashes, and per-band hashes of the frame in the target.
    op_hashes: Vec<u64>,
    band_hashes: Vec<u64>,
    hashed_size: (usize, usize),
    damage: Vec<Range<usize>>,
    /// The last frame's primitives as words, to detect identical frames, and the
    /// texture version counter when it was drawn.
    signature: Vec<u32>,
    signature_next: Vec<u32>,
    versions_drawn: u64,
    /// Threads for slow frames (including the caller), and the pool, made on first use.
    threads: usize,
    pool: Option<pool::Pool>,
    /// Recent single-threaded raster time per pixel.
    ns_per_pixel: f64,
}

impl Default for Renderer {
    fn default() -> Self {
        Self::with_threads(pool::default_workers() + 1)
    }
}

impl Renderer {
    /// A renderer using up to `threads` threads (including the caller) for slow frames.
    pub fn with_threads(threads: usize) -> Self {
        Self {
            textures: HashMap::new(),
            versions: 0,
            ops: Vec::new(),
            edges: Vec::new(),
            bins: Vec::new(),
            slots: Vec::new(),
            op_hashes: Vec::new(),
            band_hashes: Vec::new(),
            hashed_size: (0, 0),
            damage: Vec::new(),
            signature: Vec::new(),
            signature_next: Vec::new(),
            versions_drawn: 0,
            threads: threads.max(1),
            pool: None,
            ns_per_pixel: 0.0,
        }
    }

    /// Threads used for slow frames, including the caller.
    pub fn threads(&self) -> usize {
        self.threads
    }

    /// Applies `delta.set`, renders, then applies `delta.free`. With `reuse`, the
    /// target holds the previous frame and only changed bands are drawn.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        target: &mut [u32],
        width: usize,
        height: usize,
        pixels_per_point: f32,
        clear: Color32,
        primitives: &[ClippedPrimitive],
        mut delta: TexturesDelta,
        reuse: bool,
    ) {
        self.set_textures(&mut delta);
        let size = (width, height);
        self.draw(target, size, pixels_per_point, clear, primitives, reuse);
        self.free_textures(delta);
    }

    pub fn set_textures(&mut self, delta: &mut TexturesDelta) {
        for (id, deltas) in std::mem::take(&mut delta.set) {
            for d in &deltas {
                self.set_texture(id, d);
            }
        }
    }

    pub fn free_textures(&mut self, mut delta: TexturesDelta) {
        for id in std::mem::take(&mut delta.free) {
            self.textures.remove(&id);
        }
    }

    /// Number of live textures (for tests and diagnostics).
    pub fn texture_count(&self) -> usize {
        self.textures.len()
    }

    /// Bytes held by all textures.
    pub fn texture_bytes(&self) -> usize {
        self.textures.values().map(|s| s.texture.bytes()).sum()
    }

    /// Rows drawn by the last frame, as sorted, merged ranges. Empty when nothing
    /// changed.
    pub fn damage(&self) -> &[Range<usize>] {
        &self.damage
    }

    fn set_texture(&mut self, id: TextureId, delta: &ImageDelta) {
        let ImageData::Color(image) = &delta.image;
        let [w, h] = image.resolution();
        self.versions += 1;
        let version = self.versions;
        match delta.pos {
            None if w == 0 || h == 0 => {
                // Nothing to sample: meshes using it are skipped (transparent).
                self.textures.remove(&id);
            }
            None => {
                let texture = Texture::new(w, h, image.pixels(), delta.options);
                self.textures.insert(id, Slot { texture, version });
            }
            Some([x, y]) => {
                if let Some(slot) = self.textures.get_mut(&id) {
                    slot.texture.update(x, y, w, image.pixels());
                    slot.version = version;
                }
            }
        }
    }

    /// Clears `target` to `clear` and draws `primitives` into it.
    pub fn render(
        &mut self,
        target: &mut [u32],
        width: usize,
        height: usize,
        pixels_per_point: f32,
        clear: Color32,
        primitives: &[ClippedPrimitive],
    ) {
        let size = (width, height);
        self.draw(target, size, pixels_per_point, clear, primitives, false);
    }

    fn draw(
        &mut self,
        target: &mut [u32],
        (width, height): (usize, usize),
        pixels_per_point: f32,
        clear: Color32,
        primitives: &[ClippedPrimitive],
        reuse: bool,
    ) {
        assert!(target.len() >= width * height, "target too small");
        self.damage.clear();
        if width == 0 || height == 0 {
            return;
        }
        let target = &mut target[..width * height];
        // An exact copy of the last frame (egui often repaints once more after
        // input with nothing changed): nothing to draw.
        let frame = (width, height, pixels_per_point.to_bits(), clear.to_array());
        signature(&mut self.signature_next, frame, primitives);
        let same =
            reuse && self.signature_next == self.signature && self.versions == self.versions_drawn;
        std::mem::swap(&mut self.signature, &mut self.signature_next);
        self.versions_drawn = self.versions;
        if same {
            return;
        }
        self.build_ops(width, height, pixels_per_point, primitives);

        let bands = height.div_ceil(BAND);
        self.bins.resize_with(bands, Vec::new);
        for bin in &mut self.bins {
            bin.clear();
        }
        for (i, op) in self.ops.iter().enumerate() {
            let (y0, y1) = op.rows();
            for bin in &mut self.bins[y0 as usize / BAND..=(y1 as usize - 1) / BAND] {
                bin.push(i as u32);
            }
        }

        // Which bands differ from the frame already in the target.
        let clear = raster::pack(unpack(clear));
        self.hash_ops();
        let reuse = reuse && self.hashed_size == (width, height);
        self.hashed_size = (width, height);
        self.band_hashes.resize(bands, 0);
        let mut dirty = vec![false; bands];
        for (band, d) in dirty.iter_mut().enumerate() {
            let mut h = Fx(clear as u64);
            for &i in &self.bins[band] {
                h.write_u64(self.op_hashes[i as usize]);
            }
            *d = !reuse || h.0 != self.band_hashes[band];
            self.band_hashes[band] = h.0;
        }
        for (band, _) in dirty.iter().enumerate().filter(|(_, d)| **d) {
            let rows = band * BAND..((band + 1) * BAND).min(height);
            match self.damage.last_mut() {
                Some(last) if last.end == rows.start => last.end = rows.end,
                _ => self.damage.push(rows),
            }
        }

        let ops = &self.ops;
        let edges = &self.edges;
        let bins = &self.bins;
        let slots: Vec<&Texture> = self
            .slots
            .iter()
            .map(|id| &self.textures[id].texture)
            .collect();
        let chunks: Vec<Mutex<(usize, &mut [u32])>> = target
            .chunks_mut(BAND * width)
            .enumerate()
            .filter(|(band, _)| dirty[*band])
            .map(Mutex::new)
            .collect();
        let draw_band = |k: usize| {
            let mut chunk = chunks[k].lock().unwrap_or_else(|e| e.into_inner());
            let band = chunk.0;
            let pixels = &mut *chunk.1;
            let y0 = (band * BAND) as i32;
            let y1 = y0 + (pixels.len() / width) as i32;
            let band = Band {
                pixels,
                width,
                y0,
                y1,
                edges,
                slots: &slots,
            };
            band.draw(ops, &bins[y0 as usize / BAND], clear);
        };
        // One thread costs the least CPU time in total; the pool only shortens frames
        // that would take long on one thread (large windows on slower CPUs).
        let pixels = (chunks.len() * BAND * width) as f64;
        let slow = self.ns_per_pixel * pixels > POOL_ABOVE.as_nanos() as f64;
        if slow && self.threads > 1 {
            let pool = self
                .pool
                .get_or_insert_with(|| pool::Pool::new(self.threads - 1));
            pool.run(chunks.len(), &draw_band);
        } else {
            let start = std::time::Instant::now();
            (0..chunks.len()).for_each(draw_band);
            let ns = start.elapsed().as_nanos() as f64 / pixels.max(1.0);
            self.ns_per_pixel = if self.ns_per_pixel == 0.0 {
                ns
            } else {
                0.8 * self.ns_per_pixel + 0.2 * ns
            };
        }
    }

    /// Hashes every op with the versions of the textures it samples.
    fn hash_ops(&mut self) {
        let slot_hashes: Vec<u64> = self
            .slots
            .iter()
            .map(|id| {
                let mut h = Fx(0);
                id.hash(&mut h);
                h.write_u64(self.textures[id].version);
                h.0
            })
            .collect();
        self.op_hashes.clear();
        for op in &self.ops {
            self.op_hashes.push(op.hash(&self.edges, &slot_hashes));
        }
    }

    fn build_ops(
        &mut self,
        width: usize,
        height: usize,
        ppp: f32,
        primitives: &[ClippedPrimitive],
    ) {
        self.ops.clear();
        self.edges.clear();
        self.slots.clear();
        let screen = Clip {
            x0: 0,
            y0: 0,
            x1: width as i32,
            y1: height as i32,
        };
        for prim in primitives {
            let clip = to_clip(prim.clip_rect, ppp, screen);
            if clip.is_empty() {
                continue;
            }
            match &prim.primitive {
                Primitive::Mesh(mesh) => self.mesh_ops(mesh, clip, ppp),
                Primitive::Clear(rect) => {
                    let r = intersect(to_clip(*rect, ppp, screen), clip);
                    if !r.is_empty() {
                        self.ops.push(Op::Clear(r));
                    }
                }
                Primitive::Callback(_) => {}
            }
        }
    }

    fn mesh_ops(&mut self, mesh: &Mesh, clip: Clip, ppp: f32) {
        let Some(Slot { texture: tex, .. }) = self.textures.get(&mesh.texture_id) else {
            return;
        };
        let v = &mesh.vertices;
        let idx = &mesh.indices;
        let tri_at = |i: usize| [idx[i], idx[i + 1], idx[i + 2]];
        let mut slot = None;
        let mut fan: Vec<u32> = Vec::new();
        let mut i = 0;
        while i + 3 <= idx.len() {
            let t0 = tri_at(i).map(|k| &v[k as usize]);
            if i + 6 <= idx.len() {
                let t1 = tri_at(i + 3).map(|k| &v[k as usize]);
                if let Some(quad) = as_rect(t0, t1, ppp) {
                    i += 6;
                    let Some(r) = quad.clipped(clip) else {
                        continue;
                    };
                    let color = unpack(t0[0].color);
                    let op = if quad.uv_constant() {
                        let c = modulate(color, tex.sample(quad.u[0], quad.v[0]));
                        Op::Rect {
                            clip: r,
                            color: c,
                            tex: None,
                        }
                    } else {
                        let s =
                            *slot.get_or_insert_with(|| slot_of(&mut self.slots, mesh.texture_id));
                        Op::Rect {
                            clip: r,
                            color,
                            tex: Some((s, quad.uv_mapping())),
                        }
                    };
                    self.ops.push(op);
                    continue;
                }
                if transparent_strip(t0, t1, ppp) {
                    i += 6;
                    continue;
                }
            }

            let Some(geom) = TriGeom::new(t0, ppp) else {
                i += 3;
                continue;
            };
            let color = t0[0].color;
            if t0[1].color != color || t0[2].color != color {
                i += 3;
                if let Some(bounds) = geom.bounds(clip) {
                    let mut planes = geom.planes(t0);
                    let tex = if uv_equal(t0) {
                        fold_texel(&mut planes, tex.sample(t0[0].uv.x, t0[0].uv.y));
                        None
                    } else {
                        Some(*slot.get_or_insert_with(|| slot_of(&mut self.slots, mesh.texture_id)))
                    };
                    self.ops.push(Op::Tri(Tri {
                        clip: bounds,
                        edges: geom.edges(),
                        planes,
                        tex,
                    }));
                }
                continue;
            }

            // One colour: extend into a fan of triangles sharing a hub vertex, each
            // sharing an edge with the previous one, in any index order.
            let first = tri_at(i);
            i += 3;
            fan.clear();
            let same = |k: u32| v[k as usize].color == color;
            let next = (i + 3 <= idx.len()).then(|| tri_at(i));
            let shared: Vec<u32> = next
                .map(|t| first.iter().copied().filter(|k| t.contains(k)).collect())
                .unwrap_or_default();
            match next {
                Some(t) if shared.len() == 2 && t.iter().all(|&k| same(k)) => {
                    // The hub is the shared vertex the third triangle also uses.
                    let after = (i + 6 <= idx.len()).then(|| tri_at(i + 3));
                    let hub = match after {
                        Some(t3) if !t3.contains(&shared[0]) => shared[1],
                        _ => shared[0],
                    };
                    let rim0 = first.iter().copied().find(|k| !shared.contains(k));
                    let rim1 = if hub == shared[0] {
                        shared[1]
                    } else {
                        shared[0]
                    };
                    fan.extend([hub, rim0.unwrap_or(hub), rim1]);
                    while i + 3 <= idx.len() {
                        let t = tri_at(i);
                        let last = fan[fan.len() - 1];
                        let new = t.iter().copied().find(|&k| k != hub && k != last);
                        let fits = t.contains(&hub)
                            && t.contains(&last)
                            && new.is_some_and(|k| !fan.contains(&k) && same(k));
                        let Some(new) = new.filter(|_| fits) else {
                            break;
                        };
                        fan.push(new);
                        i += 3;
                    }
                }
                _ => fan.extend(first),
            }
            let a = fan[0];
            let pts: Vec<(f32, f32)> = fan
                .iter()
                .map(|&k| (v[k as usize].pos.x * ppp, v[k as usize].pos.y * ppp))
                .collect();
            let Some(bounds) = poly_bounds(&pts, clip) else {
                continue;
            };
            let uv0 = v[a as usize].uv;
            let constant_uv = fan.iter().all(|&k| v[k as usize].uv == uv0);
            // The UV planes from the fan's largest triangle, which must predict every
            // vertex (small corner triangles give imprecise planes).
            let planes = (1..fan.len() - 1)
                .filter_map(|k| {
                    let t = [fan[0], fan[k], fan[k + 1]].map(|j| &v[j as usize]);
                    TriGeom::new(t, ppp).map(|g| (g.area.abs(), g.planes(t)))
                })
                .max_by(|x, y| x.0.total_cmp(&y.0))
                .map(|(_, p)| p);
            let Some(planes) = planes else { continue };
            let affine = constant_uv
                || fan.iter().zip(&pts).all(|(&k, &(x, y))| {
                    let uv = v[k as usize].uv;
                    (at(&planes[4], x, y) - uv.x).abs() < 1e-4
                        && (at(&planes[5], x, y) - uv.y).abs() < 1e-4
                });
            if !affine || !is_convex(&pts) {
                // Not expected from egui; draw the triangles one by one.
                for k in 1..fan.len() - 1 {
                    let t = [fan[0], fan[k], fan[k + 1]].map(|j| &v[j as usize]);
                    let Some(g) = TriGeom::new(t, ppp) else {
                        continue;
                    };
                    let Some(bounds) = g.bounds(clip) else {
                        continue;
                    };
                    let mut planes = g.planes(t);
                    let tex = if uv_equal(t) {
                        fold_texel(&mut planes, tex.sample(t[0].uv.x, t[0].uv.y));
                        None
                    } else {
                        Some(*slot.get_or_insert_with(|| slot_of(&mut self.slots, mesh.texture_id)))
                    };
                    self.ops.push(Op::Tri(Tri {
                        clip: bounds,
                        edges: g.edges(),
                        planes,
                        tex,
                    }));
                }
                continue;
            }
            let start = self.edges.len() as u32;
            let ccw = signed_area(&pts) > 0.0;
            for k in 0..pts.len() {
                let (p, q) = (pts[k], pts[(k + 1) % pts.len()]);
                self.edges.push(if ccw { edge(p, q) } else { edge(q, p) });
            }
            let edges = (start, self.edges.len() as u32 - start);
            let color = unpack(color);
            let op = if constant_uv {
                Op::Poly {
                    clip: bounds,
                    edges,
                    color: modulate(color, tex.sample(uv0.x, uv0.y)),
                    tex: None,
                }
            } else {
                let s = *slot.get_or_insert_with(|| slot_of(&mut self.slots, mesh.texture_id));
                Op::Poly {
                    clip: bounds,
                    edges,
                    color,
                    tex: Some((s, [planes[4], planes[5]])),
                }
            };
            self.ops.push(op);
        }
    }
}

/// The slot of texture `id` in this frame's slot list, adding it if needed.
fn slot_of(slots: &mut Vec<TextureId>, id: TextureId) -> u32 {
    match slots.iter().position(|s| *s == id) {
        Some(i) => i as u32,
        None => {
            slots.push(id);
            slots.len() as u32 - 1
        }
    }
}

fn uv_equal(t: [&Vertex; 3]) -> bool {
    t[1].uv == t[0].uv && t[2].uv == t[0].uv
}

/// Multiplies a constant texel into the colour planes.
fn fold_texel(planes: &mut [Plane; 6], t: [u32; 4]) {
    for (k, &t) in t.iter().enumerate() {
        let s = t as f32 / 255.0;
        for c in &mut planes[k] {
            *c *= s;
        }
    }
}

fn to_clip(r: ERect, ppp: f32, screen: Clip) -> Clip {
    // Same rounding as egui_glow's scissor rectangle.
    let c = Clip {
        x0: (r.min.x * ppp).round() as i32,
        y0: (r.min.y * ppp).round() as i32,
        x1: (r.max.x * ppp).round() as i32,
        y1: (r.max.y * ppp).round() as i32,
    };
    intersect(c, screen)
}

fn intersect(a: Clip, b: Clip) -> Clip {
    Clip {
        x0: a.x0.max(b.x0),
        y0: a.y0.max(b.y0),
        x1: a.x1.min(b.x1),
        y1: a.y1.min(b.y1),
    }
}

/// First pixel whose centre is at or after `edge`.
#[inline]
fn first_px(edge: f32) -> i32 {
    (edge - 0.5).ceil() as i32
}

/// The edge from `p` to `q`, with its origin at the smaller endpoint.
fn edge(p: (f32, f32), q: (f32, f32)) -> Edge {
    let o = if (p.1, p.0) < (q.1, q.0) { p } else { q };
    let a = p.1 - q.1;
    let inv = if a == 0.0 { 0.0 } else { 1.0 / a };
    [a, q.0 - p.0, o.0, o.1, inv, p.1.min(q.1), p.1.max(q.1)]
}

fn signed_area(pts: &[(f32, f32)]) -> f32 {
    let n = pts.len();
    (0..n)
        .map(|k| {
            let (p, q) = (pts[k], pts[(k + 1) % n]);
            p.0 * q.1 - q.0 * p.1
        })
        .sum::<f32>()
}

/// Whether the closed polygon turns the same way at every vertex.
fn is_convex(pts: &[(f32, f32)]) -> bool {
    let n = pts.len();
    let (mut pos, mut neg) = (false, false);
    for k in 0..n {
        let (a, b, c) = (pts[k], pts[(k + 1) % n], pts[(k + 2) % n]);
        let cross = (b.0 - a.0) * (c.1 - b.1) - (b.1 - a.1) * (c.0 - b.0);
        pos |= cross > 0.0;
        neg |= cross < 0.0;
    }
    !(pos && neg)
}

/// Pixel bounds of a point set within `clip`.
fn poly_bounds(pts: &[(f32, f32)], clip: Clip) -> Option<Clip> {
    let (mut x0, mut y0) = (f32::INFINITY, f32::INFINITY);
    let (mut x1, mut y1) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
    for &(x, y) in pts {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    if !(x0 < x1 && y0 < y1) {
        return None;
    }
    let b = intersect(
        Clip {
            x0: first_px(x0),
            y0: first_px(y0),
            x1: first_px(x1) + 1,
            // Rows whose centre is inside `y0..y1`: each crosses at least two edges.
            y1: first_px(y1),
        },
        clip,
    );
    (!b.is_empty()).then_some(b)
}

/// The columns `lo..hi` of row `py` inside every edge of a convex shape, within
/// `lo..hi`. `py` must be within the shape's rows (see `poly_bounds`). Only edges
/// crossing the row are evaluated: in a convex shape, the others cannot narrow it.
#[inline]
fn span(edges: &[Edge], py: i32, mut lo: i32, mut hi: i32) -> (i32, i32) {
    let cy = py as f32 + 0.5;
    for &[a, b, ox, oy, inv, y_min, y_max] in edges {
        if cy < y_min || cy > y_max {
            continue;
        }
        let r = b * (cy - oy);
        if a == 0.0 {
            // Horizontal edge: top edges (b > 0) are inclusive.
            if r < 0.0 || (r == 0.0 && b < 0.0) {
                return (0, 0);
            }
        } else {
            let k = first_px(ox - r * inv);
            if a > 0.0 {
                lo = lo.max(k);
            } else {
                hi = hi.min(k);
            }
        }
    }
    (lo, hi)
}

/// An axis-aligned quad in pixels with constant colour and separable UVs.
struct Quad {
    x: [f32; 2],
    y: [f32; 2],
    u: [f32; 2],
    v: [f32; 2],
}

impl Quad {
    fn clipped(&self, clip: Clip) -> Option<Clip> {
        let r = intersect(
            Clip {
                x0: first_px(self.x[0]),
                y0: first_px(self.y[0]),
                x1: first_px(self.x[1]),
                y1: first_px(self.y[1]),
            },
            clip,
        );
        (!r.is_empty()).then_some(r)
    }

    fn uv_constant(&self) -> bool {
        self.u[0] == self.u[1] && self.v[0] == self.v[1]
    }

    /// `[u0, du, v0, dv]` such that `u = u0 + du * px` at pixel column `px`.
    fn uv_mapping(&self) -> [f32; 4] {
        let du = (self.u[1] - self.u[0]) / (self.x[1] - self.x[0]);
        let dv = (self.v[1] - self.v[0]) / (self.y[1] - self.y[0]);
        [
            self.u[0] + (0.5 - self.x[0]) * du,
            du,
            self.v[0] + (0.5 - self.y[0]) * dv,
            dv,
        ]
    }
}

/// Recognises two triangles that together form an axis-aligned rectangle (split
/// along a diagonal) with one colour and UVs that vary per axis only.
fn as_rect(t0: [&Vertex; 3], t1: [&Vertex; 3], ppp: f32) -> Option<Quad> {
    let color = t0[0].color;
    if t0.iter().chain(&t1).any(|v| v.color != color) {
        return None;
    }
    // The two vertices of t1 shared with t0, and the one that is not.
    let shared = |v: &Vertex| t0.iter().any(|w| w.pos == v.pos && w.uv == v.uv);
    let mut extra = None;
    let mut n_shared = 0;
    for v in t1 {
        if shared(v) {
            n_shared += 1;
        } else {
            extra = Some(v);
        }
    }
    let extra = extra?;
    if n_shared != 2 {
        return None;
    }
    let corners = [t0[0], t0[1], t0[2], extra];
    let x0 = corners
        .iter()
        .map(|v| v.pos.x)
        .fold(f32::INFINITY, f32::min);
    let x1 = corners
        .iter()
        .map(|v| v.pos.x)
        .fold(f32::NEG_INFINITY, f32::max);
    let y0 = corners
        .iter()
        .map(|v| v.pos.y)
        .fold(f32::INFINITY, f32::min);
    let y1 = corners
        .iter()
        .map(|v| v.pos.y)
        .fold(f32::NEG_INFINITY, f32::max);
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    let mut u = [f32::NAN; 2];
    let mut v = [f32::NAN; 2];
    let mut seen = [false; 4];
    for c in corners {
        let xi = if c.pos.x == x0 {
            0
        } else if c.pos.x == x1 {
            1
        } else {
            return None;
        };
        let yi = if c.pos.y == y0 {
            0
        } else if c.pos.y == y1 {
            1
        } else {
            return None;
        };
        if seen[yi * 2 + xi] {
            return None;
        }
        seen[yi * 2 + xi] = true;
        if u[xi].is_nan() {
            u[xi] = c.uv.x;
        } else if u[xi] != c.uv.x {
            return None;
        }
        if v[yi].is_nan() {
            v[yi] = c.uv.y;
        } else if v[yi] != c.uv.y {
            return None;
        }
    }
    // The vertex missing from t1 must be diagonal to the extra one, so the shared
    // edge is the diagonal and the triangles don't overlap.
    let missing = t0.iter().find(|w| !t1.iter().any(|v| v.pos == w.pos))?;
    if missing.pos.x == extra.pos.x || missing.pos.y == extra.pos.y {
        return None;
    }
    Some(Quad {
        x: [x0 * ppp, x1 * ppp],
        y: [y0 * ppp, y1 * ppp],
        u,
        v,
    })
}

/// Whether two triangles form an axis-aligned rectangle whose colour fades along
/// one axis and is fully transparent at every pixel centre it covers. These are
/// the anti-aliasing feathers on straight edges that lie on pixel boundaries: the
/// only pixels they cover are centred on the outer, transparent edge.
fn transparent_strip(t0: [&Vertex; 3], t1: [&Vertex; 3], ppp: f32) -> bool {
    let mut corners: Vec<&Vertex> = t0.to_vec();
    for v in t1 {
        if !corners.iter().any(|w| w.pos == v.pos) {
            corners.push(v);
        }
    }
    if corners.len() != 4 {
        return false;
    }
    let (mut x0, mut x1) = (f32::INFINITY, f32::NEG_INFINITY);
    let (mut y0, mut y1) = (f32::INFINITY, f32::NEG_INFINITY);
    for c in &corners {
        x0 = x0.min(c.pos.x);
        x1 = x1.max(c.pos.x);
        y0 = y0.min(c.pos.y);
        y1 = y1.max(c.pos.y);
    }
    let at = |x: f32, y: f32| corners.iter().find(|c| c.pos.x == x && c.pos.y == y);
    let (Some(a), Some(b), Some(c), Some(d)) = (at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1))
    else {
        return false;
    };
    // The covered pixel centres along each axis: first..last (inclusive).
    let covered = |lo: f32, hi: f32| (first_px(lo * ppp), first_px(hi * ppp) - 1);
    let clear = |p: [u8; 4], q: [u8; 4], t: f32| {
        (0..4).all(|k| p[k] as f32 + (q[k] as f32 - p[k] as f32) * t < 1.0)
    };
    let fades = |p: &Vertex, q: &Vertex, lo: f32, hi: f32| {
        // The colour at both ends of the covered range, interpolated from p to q.
        let (first, last) = covered(lo, hi);
        if first > last {
            return true;
        }
        let t = |px: i32| ((px as f32 + 0.5) / ppp - lo) / (hi - lo);
        let (p, q) = (p.color.to_array(), q.color.to_array());
        clear(p, q, t(first)) && clear(p, q, t(last))
    };
    if a.color == c.color && b.color == d.color {
        // Fades horizontally (a vertical strip).
        fades(a, b, x0, x1)
    } else if a.color == b.color && c.color == d.color {
        fades(a, c, y0, y1)
    } else {
        false
    }
}

/// A non-degenerate triangle in pixels.
struct TriGeom {
    p: [(f32, f32); 3],
    /// Twice the signed area (positive: counter-clockwise in y-down space).
    area: f32,
}

impl TriGeom {
    fn new(t: [&Vertex; 3], ppp: f32) -> Option<Self> {
        let p = t.map(|v| (v.pos.x * ppp, v.pos.y * ppp));
        let area = (p[1].0 - p[0].0) * (p[2].1 - p[0].1) - (p[2].0 - p[0].0) * (p[1].1 - p[0].1);
        (area != 0.0 && area.is_finite()).then_some(Self { p, area })
    }

    fn bounds(&self, clip: Clip) -> Option<Clip> {
        poly_bounds(&self.p, clip)
    }

    fn edges(&self) -> [Edge; 3] {
        let [a, b, c] = self.p;
        if self.area > 0.0 {
            [edge(a, b), edge(b, c), edge(c, a)]
        } else {
            [edge(a, c), edge(c, b), edge(b, a)]
        }
    }

    /// Colour and UV planes.
    fn planes(&self, t: [&Vertex; 3]) -> [Plane; 6] {
        let attrs = t.map(|v| {
            let c = v.color;
            [
                c[0] as f32,
                c[1] as f32,
                c[2] as f32,
                c[3] as f32,
                v.uv.x,
                v.uv.y,
            ]
        });
        let (x0, y0) = self.p[0];
        let (dx1, dy1) = (self.p[1].0 - x0, self.p[1].1 - y0);
        let (dx2, dy2) = (self.p[2].0 - x0, self.p[2].1 - y0);
        let mut planes = [[0.0; 3]; 6];
        for (k, plane) in planes.iter_mut().enumerate() {
            let f0 = attrs[0][k];
            let (f1, f2) = (attrs[1][k] - f0, attrs[2][k] - f0);
            let dx = (f1 * dy2 - f2 * dy1) / self.area;
            let dy = (f2 * dx1 - f1 * dx2) / self.area;
            *plane = [f0 - dx * x0 - dy * y0, dx, dy];
        }
        planes
    }
}

#[inline]
fn at(p: &Plane, x: f32, y: f32) -> f32 {
    p[0] + p[1] * x + p[2] * y
}

/// A horizontal slice of the target being rasterized by one thread.
struct Band<'a> {
    pixels: &'a mut [u32],
    width: usize,
    y0: i32,
    y1: i32,
    edges: &'a [Edge],
    slots: &'a [&'a Texture],
}

impl Band<'_> {
    fn draw(mut self, ops: &[Op], bin: &[u32], clear: u32) {
        // Skip everything below the last op that covers the whole band.
        let (w, y0, y1) = (self.width as i32, self.y0, self.y1);
        let first = bin.iter().rposition(|&i| ops[i as usize].covers(w, y0, y1));
        if first.is_none() {
            self.pixels.fill(clear);
        }
        let mut scratch = Vec::new();
        for &i in &bin[first.unwrap_or(0)..] {
            match &ops[i as usize] {
                Op::Rect { clip, color, tex } => self.rect(*clip, *color, *tex, &mut scratch),
                Op::Poly {
                    clip,
                    edges,
                    color,
                    tex,
                } => self.poly(*clip, *edges, *color, *tex, &mut scratch),
                Op::Tri(t) => self.tri(t, &mut scratch),
                Op::Clear(clip) => {
                    for py in clip.y0.max(self.y0)..clip.y1.min(self.y1) {
                        self.row(py)[clip.x0 as usize..clip.x1 as usize].fill(0);
                    }
                }
            }
        }
    }

    #[inline]
    fn row(&mut self, py: i32) -> &mut [u32] {
        let start = (py - self.y0) as usize * self.width;
        &mut self.pixels[start..start + self.width]
    }

    fn rect(
        &mut self,
        clip: Clip,
        color: [u32; 4],
        tex: Option<(u32, [f32; 4])>,
        scratch: &mut Vec<u32>,
    ) {
        let (y0, y1) = (clip.y0.max(self.y0), clip.y1.min(self.y1));
        let (x0, x1) = (clip.x0 as usize, clip.x1 as usize);
        match tex {
            None => {
                for py in y0..y1 {
                    fill_span(&mut self.row(py)[x0..x1], color);
                }
            }
            Some((slot, [u0, du, v0, dv])) => {
                let tex = self.slots[slot as usize];
                // Pixels on texel centres, one to one: use the texels directly.
                let fixed = |t: f32, size: usize| ((t * size as f32 - 0.5) * 65_536.0) as i32;
                let step = |d: f32, size: usize| (d * size as f32 * 65_536.0) as i32;
                let n = x1.saturating_sub(x0);
                let rows = (y1 - y0).max(0) as usize;
                let fx = fixed(u0 + du * x0 as f32, tex.width);
                let fy = fixed(v0 + dv * y0 as f32, tex.height);
                let tx = aligned_start(fx, step(du, tex.width), n, tex.width);
                let ty = aligned_start(fy, step(dv, tex.height), rows, tex.height);
                if let (Some(tx), Some(ty)) = (tx, ty) {
                    for (k, py) in (y0..y1).enumerate() {
                        let texels = &tex.row(ty + k)[tx..tx + n];
                        direct_span(&mut self.row(py)[x0..x1], texels, tex, color);
                    }
                    return;
                }
                for py in y0..y1 {
                    let v = v0 + dv * py as f32;
                    let u = u0 + du * x0 as f32;
                    tex_span(&mut self.row(py)[x0..x1], tex, (u, du, v), color, scratch);
                }
            }
        }
    }

    fn poly(
        &mut self,
        clip: Clip,
        (start, n): (u32, u32),
        color: [u32; 4],
        tex: Option<(u32, [Plane; 2])>,
        scratch: &mut Vec<u32>,
    ) {
        let edges = &self.edges[start as usize..(start + n) as usize];
        let (y0, y1) = (clip.y0.max(self.y0), clip.y1.min(self.y1));
        for py in y0..y1 {
            let (lo, hi) = span(edges, py, clip.x0, clip.x1);
            if lo >= hi {
                continue;
            }
            match tex {
                None => fill_span(&mut self.row(py)[lo as usize..hi as usize], color),
                Some((slot, [pu, pv])) => {
                    let tex = self.slots[slot as usize];
                    let (cx, cy) = (lo as f32 + 0.5, py as f32 + 0.5);
                    let row = &mut self.row(py)[lo as usize..hi as usize];
                    // v drifts by less than 1/512 texel along the span: treat as constant.
                    let drift = pv[1] * tex.height as f32 * row.len() as f32;
                    if drift.abs() < 1.0 / 512.0 {
                        tex_span(
                            row,
                            tex,
                            (at(&pu, cx, cy), pu[1], at(&pv, cx, cy)),
                            color,
                            scratch,
                        );
                    } else {
                        let (mut u, mut v) = (at(&pu, cx, cy), at(&pv, cx, cy));
                        for px in row {
                            blend(px, modulate(color, tex.sample(u, v)));
                            u += pu[1];
                            v += pv[1];
                        }
                    }
                }
            }
        }
    }

    fn tri(&mut self, t: &Tri, scratch: &mut Vec<u32>) {
        let tex = t.tex.map(|s| self.slots[s as usize]);
        let (y0, y1) = (t.clip.y0.max(self.y0), t.clip.y1.min(self.y1));
        let d = t.planes.map(|p| p[1]);
        for py in y0..y1 {
            let (lo, hi) = span(&t.edges, py, t.clip.x0, t.clip.x1);
            if lo >= hi {
                continue;
            }
            let (cx, cy) = (lo as f32 + 0.5, py as f32 + 0.5);
            let mut f = t.planes.map(|p| at(&p, cx, cy));
            let n = (hi - lo) as f32;
            let row = &mut self.row(py)[lo as usize..hi as usize];
            // Colour (nearly) constant along the row, as in horizontal feathers:
            // one colour for the whole span, using the span fast paths.
            let flat_v = tex.is_none_or(|tex| (d[5] * tex.height as f32 * n).abs() < 1.0 / 512.0);
            if flat_v && d[..4].iter().all(|dc| (dc * n).abs() < 0.5) {
                let mid = |k: usize| chan(f[k] + d[k] * (n - 1.0) * 0.5);
                let c = [mid(0), mid(1), mid(2), mid(3)];
                match tex {
                    _ if c == [0; 4] => {}
                    None => fill_span(row, c),
                    Some(tex) => tex_span(row, tex, (f[4], d[4], f[5]), c, scratch),
                }
                continue;
            }
            for px in row {
                let c = [chan(f[0]), chan(f[1]), chan(f[2]), chan(f[3])];
                // Feather pixels on a shape's outer edge are fully transparent.
                if c != [0; 4] {
                    let c = match tex {
                        Some(tex) => modulate(c, tex.sample(f[4], f[5])),
                        None => c,
                    };
                    blend(px, c);
                }
                for k in 0..6 {
                    f[k] += d[k];
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
