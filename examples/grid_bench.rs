//! Grid rendering benchmark over a synthetic library (see `render::bench`).
//!
//! ```text
//! cargo run --release --example grid_bench -- [mode] [options]
//!   modes: --paced (default; 60 fps continuous scroll) --notch --hold --offscreen
//!   --size WxH (physical pixels)  --clips N  --frames N  --threads N
//!   --pos X,Y (window position, pixels)  --borderless  --ppp X (offscreen only)
//! ```

use replayrack::render::bench::{self, Mode};
use replayrack::render::runner;
use std::cell::RefCell;
use std::rc::Rc;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut mode = "paced".to_owned();
    let (mut size, mut pos) = (None, None);
    let (mut clips, mut frames, mut ppp, mut borderless) = (10_000, 600, 1.0, false);
    let mut threads = None;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut value = || it.next().unwrap_or_default();
        let pair = |v: String, sep: char| -> Option<(String, String)> {
            v.split_once(sep).map(|(a, b)| (a.to_owned(), b.to_owned()))
        };
        match a.as_str() {
            "--paced" | "--notch" | "--hold" | "--offscreen" => mode = a[2..].to_owned(),
            "--borderless" => borderless = true,
            "--size" => {
                let (w, h) = pair(value(), 'x').expect("--size WxH");
                size = Some([w.parse()?, h.parse()?]);
            }
            "--pos" => {
                let (x, y) = pair(value(), ',').expect("--pos X,Y");
                pos = Some([x.parse()?, y.parse()?]);
            }
            "--clips" => clips = value().parse()?,
            "--frames" => frames = value().parse()?,
            "--ppp" => ppp = value().parse()?,
            "--threads" => threads = Some(value().parse::<usize>()?),
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    if let Some(n) = threads {
        std::env::set_var("REPLAYRACK_RENDER_THREADS", n.to_string());
    }
    let threads = replayrack::render::Renderer::default().threads();

    if mode == "offscreen" {
        let [w, h] = size.unwrap_or([1280, 800]);
        let b = bench::offscreen(clips, (w as usize, h as usize), ppp, frames, threads);
        bench::report(&format!("offscreen ppp {ppp}"), &b, threads);
        return Ok(());
    }
    let mode = match mode.as_str() {
        "notch" => Mode::Notch,
        "hold" => Mode::Hold,
        _ => Mode::Paced,
    };
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("ReplayRack (bench)")
        .with_inner_size([1280.0, 800.0])
        .with_decorations(!borderless);
    if let Some([x, y]) = pos {
        viewport = viewport.with_position([x as f32, y as f32]);
    }
    let pixels = runner::Pixels {
        size,
        position: pos,
        ..Default::default()
    };
    let report = Rc::new(RefCell::new(None));
    let out = report.clone();
    runner::run(viewport, pixels, move |ctx| Reporter {
        bench: Some(bench::GridBench::new(ctx, clips, mode, frames)),
        out,
    })?;
    if let Some(b) = report.borrow().as_ref() {
        bench::report("window", b, threads);
    }
    Ok(())
}

/// Hands the bench back to `main` on exit, for the report.
struct Reporter {
    bench: Option<bench::GridBench>,
    out: Rc<RefCell<Option<bench::GridBench>>>,
}

impl runner::Shell for Reporter {
    fn show(&mut self, ui: &mut egui::Ui) {
        if let Some(b) = &mut self.bench {
            runner::Shell::show(b, ui);
        }
    }
    fn filter_input(&mut self, raw: &mut egui::RawInput) {
        if let Some(b) = &mut self.bench {
            runner::Shell::filter_input(b, raw);
        }
    }
    fn frame_done(&mut self, timing: &runner::FrameTiming) -> bool {
        self.bench
            .as_mut()
            .is_none_or(|b| runner::Shell::frame_done(b, timing))
    }
    fn shutdown(&mut self, _viewport: &egui::ViewportInfo) {
        *self.out.borrow_mut() = self.bench.take();
    }
}
