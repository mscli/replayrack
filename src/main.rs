#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use replayrack::render::runner;
use replayrack::ui::native;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = replayrack::app::STARTED.set(std::time::Instant::now());
    // Started by an update: let the old version exit first, then remove it.
    replayrack::update::finish_update();
    // Running in the tray already: show that window instead of a second recorder.
    if replayrack::tray::open_running() {
        return Ok(());
    }
    let config = replayrack::config::Config::load().unwrap_or_else(|e| {
        eprintln!("config: {e}");
        Default::default()
    });
    let font = native::system_font();
    let viewport = native::viewport(config.window);
    let pixels = runner::Pixels {
        start_in_tray: std::env::args().any(|a| a == replayrack::autostart::TRAY_FLAG),
        ..Default::default()
    };
    runner::run(viewport, pixels, move |ctx| {
        replayrack::app::App::new(ctx, config, font)
    })
}
