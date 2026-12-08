//! The whole app driven headless: a real library on disk, real scanning and file
//! watching, and synthetic keyboard input fed frame by frame. No window opens,
//! and the user's configuration and cache are not touched (`REPLAYRACK_HOME`
//! points to a temporary folder).

use egui::{Event, Key, Modifiers, Pos2, Rect, Vec2};
use replayrack::app::App;
use replayrack::config::Config;
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct Harness {
    ctx: egui::Context,
    app: App,
    _home: tempfile::TempDir,
    library: tempfile::TempDir,
}

impl Harness {
    /// A library of five clips in two game folders and the root.
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        // Read when the app starts; this test binary has one test, so no other
        // thread reads it concurrently.
        std::env::set_var("REPLAYRACK_HOME", home.path());
        let library = tempfile::tempdir().unwrap();
        for (dir, name) in [
            ("Game A", "alpha run.mp4"),
            ("Game A", "beta.mp4"),
            ("Game B", "gamma.mp4"),
            ("Game B", "delta.mp4"),
            ("", "loose.mp4"),
        ] {
            let d = library.path().join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(name), b"not really a video").unwrap();
        }
        let config = Config {
            roots: vec![library.path().to_owned()],
            hover_preview: false,
            ..Config::default()
        };
        let ctx = egui::Context::default();
        let app = App::new(&ctx, config, None);
        let mut h = Self {
            ctx,
            app,
            _home: home,
            library,
        };
        h.wait("the library to load", |h| h.app.shown().len() == 5);
        h
    }

    /// Runs one frame with `events`.
    fn frame(&mut self, events: Vec<Event>) {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1600.0, 900.0))),
            events,
            ..Default::default()
        };
        let app = &mut self.app;
        self.ctx
            .run_ui(input, |ui| app.show(ui))
            .drop_without_applying_deltas();
    }

    /// Presses and releases `key`, a frame each.
    fn key(&mut self, key: Key, modifiers: Modifiers) {
        let event = |pressed| Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        };
        self.frame(vec![event(true)]);
        self.frame(vec![event(false)]);
    }

    fn text(&mut self, text: &str) {
        self.frame(vec![Event::Text(text.into())]);
        self.frame(vec![]);
    }

    /// Runs frames until `done` holds (background scans and the watcher).
    fn wait(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !done(self) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            self.frame(vec![]);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn names(paths: &[PathBuf]) -> Vec<String> {
        paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    fn shown(&self) -> Vec<String> {
        Self::names(&self.app.shown())
    }

    fn selected(&self) -> Vec<String> {
        Self::names(&self.app.selected())
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.library.path().join(rel)
    }
}

#[test]
fn library_search_selection_and_rename() {
    let mut h = Harness::new();
    let all = h.shown();
    // Games first (alphabetical by default sort ties aside), "Other" last.
    assert_eq!(all.last().map(String::as_str), Some("loose.mp4"), "{all:?}");

    // Search: `/` focuses the field; typing filters, Esc clears.
    h.key(Key::Slash, Modifiers::NONE);
    h.text("alpha");
    assert_eq!(h.shown(), ["alpha run.mp4"]);
    h.key(Key::Escape, Modifiers::NONE);
    assert_eq!(h.shown(), all);

    // The arrow keys select; Ctrl+A selects everything shown.
    h.key(Key::ArrowRight, Modifiers::NONE);
    assert_eq!(h.selected(), [all[0].clone()]);
    h.key(Key::ArrowRight, Modifiers::NONE);
    assert_eq!(h.selected(), [all[1].clone()]);
    h.key(Key::A, Modifiers::COMMAND);
    let mut picked = h.selected();
    picked.sort();
    let mut sorted = all.clone();
    sorted.sort();
    assert_eq!(picked, sorted);

    // F2 renames the focused clip on disk; the watcher brings the new name in.
    h.key(Key::ArrowRight, Modifiers::NONE);
    let target = h.selected()[0].clone();
    let old = h.app.selected()[0].clone();
    h.key(Key::F2, Modifiers::NONE);
    h.key(Key::A, Modifiers::COMMAND);
    h.text("renamed.mp4");
    h.key(Key::Enter, Modifiers::NONE);
    let new = old.with_file_name("renamed.mp4");
    h.wait("the rename to show", |h| {
        h.app.shown().contains(&new) && !h.app.shown().contains(&old)
    });
    assert!(new.is_file() && !old.exists(), "renamed {target} on disk");
    assert!(new.starts_with(h.path("")));
    assert_eq!(h.shown().len(), 5);

    // A file added on disk appears without a rescan.
    std::fs::write(h.path("Game B").join("epsilon.mp4"), b"x").unwrap();
    h.wait("a new file to show", |h| h.shown().len() == 6);

    // The app's folders are the temporary home, not the user's.
    assert!(replayrack::config::cache_dir().starts_with(h._home.path()));
    assert!(replayrack::config::config_path().starts_with(h._home.path()));
}
