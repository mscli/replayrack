use super::*;
use egui::epaint::{ImageDelta, Mesh, Vertex, WHITE_UV};
use egui::{pos2, ColorImage, Pos2, TextureOptions, Vec2};

const W: usize = 16;
const H: usize = 16;

fn screen() -> ERect {
    ERect::from_min_size(Pos2::ZERO, Vec2::new(W as f32, H as f32))
}

/// A renderer with a 2x2 white "font" texture as the default texture.
fn renderer() -> Renderer {
    let mut r = Renderer::default();
    let mut delta = TexturesDelta::default();
    delta.set.insert(
        TextureId::default(),
        [ImageDelta::full(
            ColorImage::filled([2, 2], Color32::WHITE),
            TextureOptions::LINEAR,
        )]
        .into(),
    );
    r.set_textures(&mut delta);
    r
}

fn draw(r: &mut Renderer, prims: Vec<ClippedPrimitive>) -> Vec<u32> {
    let mut px = vec![0u32; W * H];
    r.render(&mut px, W, H, 1.0, Color32::BLACK, &prims);
    px
}

fn mesh_prim(mesh: Mesh) -> ClippedPrimitive {
    ClippedPrimitive {
        clip_rect: screen(),
        primitive: Primitive::Mesh(mesh),
    }
}

fn rect_mesh(rect: ERect, color: Color32) -> Mesh {
    let mut m = Mesh::default();
    m.add_colored_rect(rect, color);
    m
}

fn count(px: &[u32], value: u32) -> usize {
    px.iter().filter(|&&p| p == value).count()
}

#[test]
fn opaque_rect_covers_pixel_centres() {
    let mut r = renderer();
    let rect = ERect::from_min_max(pos2(2.0, 3.0), pos2(6.0, 5.0));
    let px = draw(&mut r, vec![mesh_prim(rect_mesh(rect, Color32::RED))]);
    assert_eq!(count(&px, 0xFF0000), 8);
    assert_eq!(px[3 * W + 2], 0xFF0000);
    assert_eq!(px[5 * W + 2], 0);
    assert_eq!(px[3 * W + 6], 0);
}

#[test]
fn clip_rect_scissors() {
    let mut r = renderer();
    let mut prim = mesh_prim(rect_mesh(screen(), Color32::GREEN));
    prim.clip_rect = ERect::from_min_max(pos2(4.0, 4.0), pos2(8.0, 6.0));
    let px = draw(&mut r, vec![prim]);
    assert_eq!(count(&px, 0x00FF00), 8);
}

#[test]
fn premultiplied_blending() {
    let mut r = renderer();
    let white = rect_mesh(screen(), Color32::WHITE);
    // 50 % black over white.
    let half = rect_mesh(screen(), Color32::from_black_alpha(128));
    let px = draw(&mut r, vec![mesh_prim(white), mesh_prim(half)]);
    let v = px[0] & 0xFF;
    assert!((126..=128).contains(&v), "{v:x}");
}

#[test]
fn shared_edges_are_drawn_once() {
    // A translucent quad whose vertex colours differ slightly, so it takes the
    // triangle path; every pixel must be blended exactly once.
    let mut r = renderer();
    let mut m = Mesh::default();
    let c = Color32::from_white_alpha(100);
    let c2 = Color32::from_rgba_premultiplied(100, 100, 100, 100);
    for (pos, color) in [
        (pos2(0.3, 0.7), c),
        (pos2(15.2, 0.1), c2),
        (pos2(0.0, 14.6), c),
        (pos2(15.9, 16.0), c),
    ] {
        m.vertices.push(Vertex {
            pos,
            uv: WHITE_UV,
            color,
        });
    }
    m.indices = vec![0, 1, 2, 2, 1, 3];
    let px = draw(&mut r, vec![mesh_prim(m)]);
    // Double-blended pixels would be about 0x9C; single ones are at most 0x64.
    assert!(px.iter().all(|&p| (p & 0xFF) <= 0x64), "double blend");
    assert!(count(&px, 0) < W * H / 4);
}

#[test]
fn rect_fast_path_matches_triangle_path() {
    let rect = ERect::from_min_max(pos2(1.3, 2.6), pos2(9.5, 11.5));
    let color = Color32::from_rgba_premultiplied(40, 80, 120, 200);
    let mut r = renderer();
    let fast = draw(&mut r, vec![mesh_prim(rect_mesh(rect, color))]);
    // The same rectangle as two separate meshes is never merged into a quad.
    let mut m = rect_mesh(rect, color);
    let second: Vec<u32> = m.indices.split_off(3);
    let mut m2 = m.clone();
    m2.indices = second;
    let slow = draw(&mut r, vec![mesh_prim(m), mesh_prim(m2)]);
    assert_eq!(fast, slow);
}

#[test]
fn textures_are_sampled_and_updated() {
    let mut r = renderer();
    let id = TextureId::User(7);
    let mut delta = TexturesDelta::default();
    let mut img = ColorImage::filled([4, 4], Color32::BLUE);
    img.pixels_mut()[0] = Color32::RED;
    delta
        .set
        .insert(id, [ImageDelta::full(img, TextureOptions::NEAREST)].into());
    r.set_textures(&mut delta);

    let mesh = || {
        let mut m = Mesh::with_texture(id);
        m.add_rect_with_uv(
            ERect::from_min_size(Pos2::ZERO, Vec2::splat(8.0)),
            ERect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        m
    };
    let px = draw(&mut r, vec![mesh_prim(mesh())]);
    assert_eq!(px[0], 0xFF0000);
    assert_eq!(px[W + 1], 0xFF0000);
    assert_eq!(px[2], 0x0000FF);

    // Partial update of the top-left texel.
    let mut delta = TexturesDelta::default();
    delta.set.insert(
        id,
        [ImageDelta::partial(
            [0, 0],
            ColorImage::filled([1, 1], Color32::GREEN),
            TextureOptions::NEAREST,
        )]
        .into(),
    );
    delta.free.insert(TextureId::User(99));
    r.set_textures(&mut delta);
    r.free_textures(delta);
    let px = draw(&mut r, vec![mesh_prim(mesh())]);
    assert_eq!(px[0], 0x00FF00);

    let mut delta = TexturesDelta::default();
    delta.free.insert(id);
    r.free_textures(delta);
    assert_eq!(r.texture_count(), 1);
    // A mesh with a missing texture is skipped.
    assert_eq!(count(&draw(&mut r, vec![mesh_prim(mesh())]), 0), W * H);
}

#[test]
fn bands_split_tall_targets() {
    let mut r = renderer();
    let (w, h) = (8, 100);
    let mut px = vec![0u32; w * h];
    let prims = vec![ClippedPrimitive {
        clip_rect: ERect::EVERYTHING,
        primitive: Primitive::Mesh(rect_mesh(
            ERect::from_min_max(pos2(0.0, 10.0), pos2(8.0, 90.0)),
            Color32::WHITE,
        )),
    }];
    r.render(&mut px, w, h, 1.0, Color32::BLACK, &prims);
    assert_eq!(count(&px, 0xFFFFFF), 8 * 80);
}

#[test]
fn renders_egui_text_and_widgets() {
    let ctx = egui::Context::default();
    let mut r = Renderer::default();
    let mut px = vec![0u32; 200 * 100];
    for _ in 0..2 {
        let input = egui::RawInput {
            screen_rect: Some(ERect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0))),
            ..Default::default()
        };
        let out = ctx.run_ui(input, |ui| {
            ui.label("Hello");
            let _ = ui.button("Button");
        });
        let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
        let bg = ctx.global_style().visuals.panel_fill;
        r.paint(
            &mut px,
            200,
            100,
            1.0,
            bg,
            &prims,
            out.textures_delta,
            false,
        );
    }
    let bg = raster::pack(unpack(ctx.global_style().visuals.panel_fill));
    let drawn = px.iter().filter(|&&p| p != bg).count();
    assert!(drawn > 100, "only {drawn} pixels drawn");
}

#[test]
#[ignore]
fn perf_tex_span() {
    let tex = raster::Texture::new(
        320,
        180,
        &(0..320 * 180)
            .map(|i| Color32::from_gray((i % 251) as u8))
            .collect::<Vec<_>>(),
        TextureOptions::LINEAR,
    );
    let mut row = vec![0u32; 244];
    let mut scratch = Vec::new();
    for k in 0..165 * 137 * 4 {
        raster::tex_span(
            &mut row,
            &tex,
            (0.002, 1.0 / 244.0, (k % 137) as f32 / 137.0),
            [255; 4],
            &mut scratch,
        );
    }
    let t = std::time::Instant::now();
    for k in 0..165 * 137 {
        let v = (k % 137) as f32 / 137.0;
        raster::tex_span(
            &mut row,
            &tex,
            (0.002, 1.0 / 244.0, v),
            [255; 4],
            &mut scratch,
        );
    }
    let e = t.elapsed();
    println!(
        "{:?} total, {:.2} ns/px",
        e,
        e.as_nanos() as f64 / (165.0 * 137.0 * 244.0)
    );
    assert!(row[3] != 0);
}

#[test]
#[ignore]
fn perf_tex_span_nearest() {
    let tex = raster::Texture::new(
        320,
        180,
        &(0..320 * 180)
            .map(|i| Color32::from_gray((i % 251) as u8))
            .collect::<Vec<_>>(),
        TextureOptions::NEAREST,
    );
    let mut row = vec![0u32; 244];
    let mut scratch = Vec::new();
    let t = std::time::Instant::now();
    for k in 0..165 * 137 {
        raster::tex_span(
            &mut row,
            &tex,
            (0.002, 1.0 / 244.0, (k % 137) as f32 / 137.0),
            [255; 4],
            &mut scratch,
        );
    }
    let e = t.elapsed();
    println!(
        "nearest {:.2} ns/px",
        e.as_nanos() as f64 / (165.0 * 137.0 * 244.0)
    );
    let t = std::time::Instant::now();
    for k in 0..165 * 137 {
        raster::fill_span(&mut row, [k as u32 & 3, 5, 5, 0]);
    }
    let e = t.elapsed();
    println!(
        "additive fill {:.2} ns/px",
        e.as_nanos() as f64 / (165.0 * 137.0 * 244.0)
    );
    assert!(row[3] != 0);
}

#[test]
fn swar_blends_match_reference() {
    for d in [0u32, 0x00FF_FFFF, 0x0012_3456, 0x0080_7F01] {
        for s in [0u32, 0x0001_0203, 0x00FF_FF00, 0x0080_8080] {
            let sat = |sh: u32| (((d >> sh) & 255) + ((s >> sh) & 255)).min(255) << sh;
            assert_eq!(
                raster::add_sat(d, s),
                sat(16) | sat(8) | sat(0),
                "{d:x} {s:x}"
            );
        }
        // Coverage blending equals modulate + blend.
        let color = [40, 80, 120, 200];
        for k in [0u32, 1, 128, 254, 255] {
            let texel = k * 0x0101_0101;
            let mut row = [d];
            raster::coverage_span(&mut row, &[texel], raster::pack_argb(color));
            let mut want = d;
            raster::blend(&mut want, modulate(color, raster::unword(texel)));
            assert_eq!(row[0], want, "{d:x} {k}");
        }
    }
}

#[test]
fn aligned_textures_are_copied_exactly() {
    let mut r = renderer();
    let id = TextureId::User(3);
    let pixels: Vec<Color32> = (0..64)
        .map(|i| Color32::from_rgb(i as u8 * 4, 255 - i as u8, 7))
        .collect();
    let mut delta = TexturesDelta::default();
    let img = ColorImage::new([8, 8], pixels.clone());
    delta
        .set
        .insert(id, [ImageDelta::full(img, TextureOptions::LINEAR)].into());
    r.set_textures(&mut delta);
    let mut m = Mesh::with_texture(id);
    m.add_rect_with_uv(
        ERect::from_min_size(pos2(4.0, 2.0), Vec2::splat(8.0)),
        ERect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
        Color32::WHITE,
    );
    let px = draw(&mut r, vec![mesh_prim(m)]);
    for y in 0..8 {
        for x in 0..8 {
            let c = pixels[y * 8 + x];
            let want = (c.r() as u32) << 16 | (c.g() as u32) << 8 | c.b() as u32;
            assert_eq!(px[(y + 2) * W + x + 4], want);
        }
    }
}

#[test]
fn unchanged_bands_are_not_redrawn() {
    let mut r = renderer();
    let (w, h) = (8, 100);
    let mut px = vec![0u32; w * h];
    let frame = |y: f32| {
        vec![ClippedPrimitive {
            clip_rect: ERect::EVERYTHING,
            primitive: Primitive::Mesh(rect_mesh(
                ERect::from_min_max(pos2(0.0, y), pos2(8.0, y + 4.0)),
                Color32::WHITE,
            )),
        }]
    };
    let paint = |r: &mut Renderer, px: &mut [u32], y: f32, reuse: bool| {
        let delta = TexturesDelta::default();
        r.paint(px, w, h, 1.0, Color32::BLACK, &frame(y), delta, reuse);
        r.damage().to_vec()
    };
    assert_eq!(paint(&mut r, &mut px, 10.0, false), vec![0..h]);
    // Identical frame: nothing to draw.
    assert!(paint(&mut r, &mut px, 10.0, true).is_empty());
    // Moved into the third band: the first and third bands change.
    assert_eq!(paint(&mut r, &mut px, 70.0, true), vec![0..32, 64..96]);
    assert_eq!(count(&px, 0xFFFFFF), 8 * 4);
}

#[test]
fn zero_size_textures_draw_nothing() {
    let mut r = renderer();
    let id = TextureId::User(5);
    for size in [[0, 0], [0, 4], [4, 0]] {
        let mut delta = TexturesDelta::default();
        let img = ColorImage::new(size, Vec::new());
        delta
            .set
            .insert(id, [ImageDelta::full(img, TextureOptions::LINEAR)].into());
        r.set_textures(&mut delta);
        let mut m = Mesh::with_texture(id);
        m.add_rect_with_uv(
            ERect::from_min_size(pos2(1.3, 2.0), Vec2::splat(6.5)),
            ERect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        assert_eq!(count(&draw(&mut r, vec![mesh_prim(m)]), 0), W * H);
    }
}
