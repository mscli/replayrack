//! Joins the library, workers and UI.
//!
//! The UI thread only drains channels and draws. Disk work runs elsewhere: a
//! library thread (cache load, watcher start, rescan, cache save), the media
//! worker pool, an mpv thread and an I/O thread for file operations.

use crate::config::{self, Config, SortKey};
use crate::editor::{Editor, EditorEvent};
use crate::library::{cache, scan, watch, Index};
use crate::media::{Job, MediaWorkers};
use crate::model::{is_video, Clip, LibEvent, ThumbState};
use crate::mpv::Mpv;
use crate::recorder::{self, Recorder};
use crate::render::runner::ChildRect;
use crate::ui::native::{self, WheelStep};
use crate::ui::{grid::Grid, keys, search, UiAction, UiState, View};
use crossbeam_channel::{unbounded, Receiver, Sender};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Task = Box<dyn FnOnce() + Send>;

/// Moves `paths` to the trash, trying again for a few seconds while another
/// program has one open (such as the hover preview still being made from it).
fn trash_retrying(paths: &[PathBuf]) -> Result<(), trash::Error> {
    let mut tries = 0;
    loop {
        // A failed attempt may have moved some already.
        let left: Vec<&PathBuf> = paths.iter().filter(|p| p.exists()).collect();
        match trash::delete_all(left) {
            Err(_) if tries < 10 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(300));
            }
            done => return done,
        }
    }
}

const CACHE_SAVE_INTERVAL: Duration = Duration::from_secs(5);

const SORTS: &[(SortKey, &str)] = &[
    (SortKey::DateDesc, "Newest first"),
    (SortKey::DateAsc, "Oldest first"),
    (SortKey::NameAsc, "Name A–Z"),
    (SortKey::NameDesc, "Name Z–A"),
    (SortKey::SizeDesc, "Largest first"),
    (SortKey::SizeAsc, "Smallest first"),
    (SortKey::DurationDesc, "Longest first"),
    (SortKey::DurationAsc, "Shortest first"),
];

pub struct App {
    config: Config,
    index: Index,
    view: View,
    view_dirty: bool,
    state: UiState,
    collapsed: HashSet<Arc<str>>,
    grid: Grid,

    events: Receiver<LibEvent>,
    events_tx: Sender<LibEvent>,
    status: Receiver<String>,
    status_tx: Sender<String>,
    message: Option<(String, Instant)>,

    media: MediaWorkers,
    library: Library,
    mpv: Sender<PathBuf>,
    io: Sender<Task>,

    roots_text: String,
    /// Starred clips, and whether only they are shown.
    /// Shared with the I/O thread, which moves a star once a rename is done.
    stars: Arc<Mutex<crate::library::stars::Stars>>,
    starred_only: bool,
    wheel_step: WheelStep,
    cache_dirty: bool,
    cache_saved: Instant,
    /// The clip editor, made on first use.
    editor: Option<Editor>,
    /// Exports for Discord in progress: the source's name and the job.
    exports: Vec<(String, crate::editor::cut::Saving)>,
    /// The replay recorder while it is on, and what it last reported.
    recorder: Option<Recorder>,
    replay: Option<recorder::State>,
    hotkey_text: String,
    bookmark_text: String,
    /// A notification waiting for the runner (a replay saved in the background).
    notice: Option<(String, String)>,
    /// Whether ReplayRack starts with Windows; read once, written on change.
    start_with_windows: bool,
    /// Checking for and installing updates, on request (background threads).
    update: Arc<Mutex<UpdateState>>,
}

/// Replay lengths offered in the menu, in seconds.
/// Where an update the user asked for stands.
#[derive(Debug, Clone, PartialEq)]
enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available(crate::update::Release),
    /// Downloading, from 0 to 1.
    Downloading(f32),
    /// The new version is in place and starting; this one closes.
    Restarting,
    Failed(String),
}

const REPLAY_LENGTHS: &[(u32, &str)] = &[
    (30, "30 seconds"),
    (60, "1 minute"),
    (120, "2 minutes"),
    (300, "5 minutes"),
    (600, "10 minutes"),
    (1200, "20 minutes"),
];

impl App {
    /// `config` and the system `font` are loaded by `main` before the window opens.
    /// `ctx` is the runner's context.
    pub fn new(ctx: &egui::Context, config: Config, font: Option<Vec<u8>>) -> Self {
        trace("app init");
        let ctx = ctx.clone();
        native::apply_style(&ctx);
        if let Some(font) = font {
            native::apply_font(&ctx, font);
        }
        let cache_dir = config::cache_dir();

        // Workers send raw events; the forwarder wakes the UI for each batch.
        let (raw_tx, raw_rx) = unbounded::<LibEvent>();
        let (events_tx, events) = unbounded();
        {
            let ctx = ctx.clone();
            let events_tx = events_tx.clone();
            std::thread::Builder::new()
                .name("events".into())
                .spawn(move || {
                    for ev in raw_rx {
                        if events_tx.send(ev).is_err() {
                            break;
                        }
                        ctx.request_repaint();
                    }
                })
                .expect("spawn events thread");
        }

        let (status_tx, status) = unbounded();
        let io = spawn_queue::<Task>("io", |task| task());
        let mpv = {
            let status_tx = status_tx.clone();
            let ctx = ctx.clone();
            let mut mpv = Mpv::new(config.mpv_path.clone());
            spawn_queue::<PathBuf>("mpv", move |path| {
                let msg = match mpv.open(&path) {
                    Ok(()) => return,
                    // No mpv anywhere: play the clip in the default player instead.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        match open::that_detached(&path) {
                            Ok(()) => "mpv was not found, so the clip opened in the default \
                                       player. Install mpv for instant playback and cutting."
                                .to_owned(),
                            Err(e) => {
                                format!("mpv was not found and the clip could not be opened: {e}")
                            }
                        }
                    }
                    Err(e) => format!("Could not open mpv: {e}"),
                };
                let _ = status_tx.send(msg);
                ctx.request_repaint();
            })
        };

        let mut grid = Grid::new(&ctx);
        grid.set_hover_preview(&ctx, config.hover_preview.then(|| cache_dir.join("thumbs")));

        let library = Library::new(cache_dir.join("index.bin"), raw_tx.clone());
        library.load(config.roots.clone(), true);

        let recorder = config
            .recorder
            .enabled
            .then(|| start_recorder(&config, &ctx))
            .flatten();

        Self {
            hotkey_text: config.recorder.hotkey.clone(),
            bookmark_text: config.recorder.bookmark_hotkey.clone(),
            notice: None,
            start_with_windows: crate::autostart::enabled(),
            update: Arc::new(Mutex::new(UpdateState::Idle)),
            recorder,
            replay: None,
            roots_text: join_roots(&config.roots),
            stars: Arc::new(Mutex::new(crate::library::stars::Stars::load(
                cache_dir.join("stars.txt"),
            ))),
            starred_only: false,
            wheel_step: WheelStep::from_system(),
            collapsed: config
                .collapsed
                .iter()
                .map(|s| Arc::from(s.as_str()))
                .collect(),
            config,
            index: Index::default(),
            view: View::default(),
            view_dirty: true,
            state: UiState::default(),
            grid,
            events,
            events_tx: raw_tx.clone(),
            status,
            status_tx,
            message: None,
            media: MediaWorkers::new(cache_dir.join("thumbs"), raw_tx),
            library,
            mpv,
            io,
            cache_dirty: false,
            cache_saved: Instant::now(),
            editor: None,
            exports: Vec::new(),
        }
    }

    fn drain_events(&mut self) {
        let mut jobs = Vec::new();
        for ev in self.events.try_iter() {
            let scanned = matches!(ev, LibEvent::Scanned(_));
            for id in self.index.apply(ev) {
                if let Some(job) = self.index.get(id).and_then(job_for) {
                    jobs.push(job);
                }
            }
            if scanned {
                // A rescan may restore clips whose work was never queued.
                jobs = self.index.clips.iter().filter_map(job_for).collect();
                trace(&format!("index: {} clips", self.index.clips.len()));
            }
            self.view_dirty = true;
            self.cache_dirty = true;
        }
        if !jobs.is_empty() {
            self.media.request(jobs);
        }
        for msg in self.status.try_iter() {
            self.message = Some((msg, Instant::now()));
        }
        let events = self
            .recorder
            .as_ref()
            .map(Recorder::poll)
            .unwrap_or_default();
        for event in events {
            match event {
                recorder::Event::State(state) => self.replay = Some(state),
                recorder::Event::Saved(path) => {
                    let name = file_name(&path);
                    let msg = format!("Saved replay \u{201c}{name}\u{201d}");
                    self.message = Some((msg, Instant::now()));
                    self.notice = Some(("Replay saved".into(), name));
                }
                recorder::Event::Marked => {
                    self.message = Some(("Moment marked".into(), Instant::now()));
                }
                recorder::Event::Error(e) => self.message = Some((e, Instant::now())),
            }
        }
    }

    fn set_recorder(&mut self, ctx: &egui::Context, on: bool) {
        self.config.recorder.enabled = on;
        // Dropping the recorder stops it.
        self.recorder = None;
        self.replay = None;
        if on {
            self.recorder = start_recorder(&self.config, ctx);
        }
        self.save_config();
    }

    /// Passes changed recorder settings or library folders to the recorder.
    fn recorder_changed(&mut self) {
        if let Some(r) = &self.recorder {
            r.update(
                self.config.recorder.clone(),
                self.config.roots.first().cloned(),
            );
        }
        self.save_config();
    }

    fn save_cache_if_due(&mut self) {
        if self.cache_dirty && self.cache_saved.elapsed() >= CACHE_SAVE_INTERVAL {
            self.library.save(self.index.clips.clone());
            self.cache_dirty = false;
            self.cache_saved = Instant::now();
        }
    }

    fn save_config(&self) {
        let cfg = self.config.clone();
        let status = self.status_tx.clone();
        let _ = self.io.send(Box::new(move || {
            if let Err(e) = cfg.save() {
                let _ = status.send(format!("Could not save settings: {e}"));
            }
        }));
    }

    fn apply_roots(&mut self) {
        let roots = parse_roots(&self.roots_text);
        if roots == self.config.roots {
            return;
        }
        self.config.roots = roots;
        self.recorder_changed();
        self.index = Index::default();
        self.state.clear_selection();
        self.view_dirty = true;
        self.library.load(self.config.roots.clone(), false);
    }

    fn perform(&mut self, ctx: &egui::Context, action: UiAction) {
        match action {
            UiAction::Edit(id) => {
                if let Some(clip) = self.index.get_mut(id) {
                    clip.is_new = false;
                    let clip = clip.clone();
                    self.state.select(id);
                    // A focused text field behind the overlay must not keep the keyboard.
                    ctx.memory_mut(|m| {
                        if let Some(focused) = m.focused() {
                            m.surrender_focus(focused);
                        }
                    });
                    let editor = self.editor.get_or_insert_with(|| {
                        Editor::new(
                            ctx.clone(),
                            config::cache_dir().join("thumbs"),
                            self.config.mpv_path.clone(),
                            self.config.save_mode,
                        )
                    });
                    editor.open(&clip);
                }
            }
            UiAction::Open(id) => {
                if let Some(clip) = self.index.get_mut(id) {
                    clip.is_new = false;
                    let _ = self.mpv.send(clip.path.clone());
                }
            }
            UiAction::Reveal(id) => {
                if let Some(path) = self.path_of(id) {
                    let status = self.status_tx.clone();
                    let _ = self.io.send(Box::new(move || {
                        if let Err(e) = reveal(&path) {
                            let _ = status.send(format!("Could not show the file: {e}"));
                        }
                    }));
                }
            }
            UiAction::CopyFile(ids) => {
                let paths: Vec<PathBuf> = ids.iter().filter_map(|&id| self.path_of(id)).collect();
                if paths.is_empty() {
                    return;
                }
                let n = paths.len();
                let msg = match crate::clipboard::copy_files(&paths) {
                    Ok(()) if n == 1 => "Copied; paste it into a chat or a folder".to_owned(),
                    Ok(()) => format!("{n} clips copied; paste them into a chat or a folder"),
                    // No file clipboard here: the paths are the next best thing.
                    Err(_) => {
                        let text: Vec<String> =
                            paths.iter().map(|p| p.display().to_string()).collect();
                        ctx.copy_text(text.join("\n"));
                        "Path copied".to_owned()
                    }
                };
                self.message = Some((msg, Instant::now()));
            }
            UiAction::ExportDiscord(id, limit) => {
                if let Some(path) = self.path_of(id) {
                    let job = crate::export::ExportJob {
                        src: path.clone(),
                        range: None,
                        limit,
                    };
                    let saving = crate::export::start(job, ctx.clone());
                    self.exports.push((file_name(&path), saving));
                }
            }
            UiAction::CopyPath(ids) => {
                let paths: Vec<String> = ids
                    .iter()
                    .filter_map(|&id| self.path_of(id))
                    .map(|p| p.display().to_string())
                    .collect();
                if !paths.is_empty() {
                    let msg = if paths.len() == 1 {
                        "Path copied".to_owned()
                    } else {
                        format!("{} paths copied", paths.len())
                    };
                    ctx.copy_text(paths.join("\n"));
                    self.message = Some((msg, Instant::now()));
                }
            }
            UiAction::BeginRename(id) => {
                if let Some(path) = self.path_of(id) {
                    let name = file_name(&path);
                    self.state.select(id);
                    self.state.renaming = Some((id, name));
                }
            }
            UiAction::Rename { id, new_name } => {
                self.state.renaming = None;
                let Some(path) = self.path_of(id) else { return };
                match rename_target(&path, &new_name) {
                    Ok(None) => {}
                    Ok(Some(target)) => {
                        let status = self.status_tx.clone();
                        let stars = self.stars.clone();
                        let _ = self.io.send(Box::new(move || {
                            if target.exists() {
                                let _ = status.send("A file with that name already exists".into());
                            } else if let Err(e) = std::fs::rename(&path, &target) {
                                let _ = status.send(format!("Could not rename: {e}"));
                            } else {
                                // Only once renamed: a failed rename keeps its star.
                                let _ = stars.lock().unwrap().rename(&path, &target);
                            }
                        }));
                    }
                    Err(msg) => self.message = Some((msg.into(), Instant::now())),
                }
            }
            UiAction::Star(ids, on) => {
                let paths: Vec<PathBuf> = ids.iter().filter_map(|&id| self.path_of(id)).collect();
                if let Err(e) = self.stars.lock().unwrap().set(&paths, on) {
                    self.message = Some((format!("Could not save the stars: {e}"), Instant::now()));
                }
                self.view_dirty = true;
            }
            UiAction::Trash(ids) => {
                let paths: Vec<PathBuf> = ids.iter().filter_map(|&id| self.path_of(id)).collect();
                if paths.is_empty() {
                    return;
                }
                // The removed clips leave the selection with them.
                self.state.picked.clear();
                let status = self.status_tx.clone();
                let events = self.events_tx.clone();
                // One operation, so the Recycle Bin restores them together.
                let _ = self.io.send(Box::new(move || match trash_retrying(&paths) {
                    Ok(()) => {
                        for path in paths {
                            let _ = events.send(LibEvent::Remove(path));
                        }
                    }
                    Err(e) => {
                        let _ = status.send(format!("Could not move to trash: {e}"));
                    }
                }));
            }
            UiAction::ToggleGroup(name) => {
                if !self.collapsed.remove(&name) {
                    self.collapsed.insert(name);
                }
                let mut names: Vec<String> = self.collapsed.iter().map(|s| s.to_string()).collect();
                names.sort();
                self.config.collapsed = names;
                self.save_config();
            }
            UiAction::Visible(ids) => self.media.prioritize(&ids),
            UiAction::FocusSearch => ctx.memory_mut(|m| m.request_focus(search_id())),
            UiAction::ChangeFolder => ctx.memory_mut(|m| m.request_focus(roots_id())),
        }
    }

    fn path_of(&self, id: u32) -> Option<PathBuf> {
        self.index.get(id).map(|c| c.path.clone())
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let search = egui::TextEdit::singleline(&mut self.state.query)
                .id(search_id())
                .hint_text("Search  /")
                .desired_width(260.0);
            if ui.add(search).changed() {
                self.view_dirty = true;
            }

            let current = SORTS
                .iter()
                .find(|(k, _)| *k == self.config.sort)
                .map_or("", |(_, l)| l);
            egui::ComboBox::from_id_salt("sort")
                .selected_text(current)
                .show_ui(ui, |ui| {
                    for &(key, label) in SORTS {
                        if ui
                            .selectable_value(&mut self.config.sort, key, label)
                            .changed()
                        {
                            self.view_dirty = true;
                            self.save_config();
                        }
                    }
                });

            if ui
                .selectable_label(self.starred_only, "Starred")
                .on_hover_text("Show only starred clips")
                .clicked()
            {
                self.starred_only = !self.starred_only;
                self.view_dirty = true;
            }

            ui.separator();
            ui.label("Folders");
            let reserved = if Recorder::supported() { 470.0 } else { 230.0 };
            let roots = egui::TextEdit::singleline(&mut self.roots_text)
                .id(roots_id())
                .hint_text("Library folder (separate several with ;)  Ctrl+L")
                .desired_width(ui.available_width() - reserved);
            let resp = ui.add(roots);
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                self.apply_roots();
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                self.version_menu(ui);
                ui.separator();
                let shown: usize = self.view.groups.iter().map(|g| g.items.len()).sum();
                ui.weak(format!("{shown} / {} clips", self.index.clips.len()));
                if Recorder::supported() {
                    ui.separator();
                    self.replay_controls(ui);
                }
            });
        });
    }

    /// The version, as a button whose menu checks for and installs updates.
    /// Nothing is checked unless the user asks.
    fn version_menu(&mut self, ui: &mut egui::Ui) {
        let state = self
            .update
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if state == UpdateState::Restarting {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
        let version = env!("CARGO_PKG_VERSION");
        let label = match &state {
            UpdateState::Available(r) => egui::RichText::new(format!("Update to {}", r.version))
                .color(ui.visuals().hyperlink_color),
            _ => egui::RichText::new(format!("v{version}")).color(ui.visuals().weak_text_color()),
        };
        let (mut check, mut install) = (false, None);
        ui.menu_button(label, |ui| {
            ui.weak(format!("ReplayRack {version}"));
            ui.separator();
            match &state {
                UpdateState::Checking => {
                    ui.weak("Checking for updates\u{2026}");
                }
                UpdateState::Available(r) => {
                    if ui
                        .button(format!("Update to {} and restart", r.version))
                        .clicked()
                    {
                        install = Some(r.clone());
                        ui.close();
                    }
                }
                UpdateState::Downloading(p) => {
                    ui.weak(format!("Downloading the update\u{2026} {:.0} %", p * 100.0));
                }
                UpdateState::Restarting => {
                    ui.weak("Restarting\u{2026}");
                }
                UpdateState::Idle | UpdateState::UpToDate | UpdateState::Failed(_) => {
                    if ui.button("Check for updates").clicked() {
                        check = true;
                    }
                    match &state {
                        UpdateState::UpToDate => {
                            ui.weak("This is the latest version");
                        }
                        UpdateState::Failed(e) => {
                            ui.weak(e.as_str());
                        }
                        _ => {}
                    }
                }
            }
        });
        if check {
            self.start_update_job(
                ui.ctx(),
                UpdateState::Checking,
                |_| match crate::update::check() {
                    Ok(Some(r)) => UpdateState::Available(r),
                    Ok(None) => UpdateState::UpToDate,
                    Err(e) => UpdateState::Failed(e),
                },
            );
        }
        if let Some(release) = install {
            self.start_update_job(ui.ctx(), UpdateState::Downloading(0.0), move |report| {
                let installed = crate::update::install(&release, |p| {
                    report(UpdateState::Downloading(p));
                })
                .and_then(|exe| crate::update::restart(&exe));
                match installed {
                    Ok(()) => UpdateState::Restarting,
                    Err(e) => UpdateState::Failed(e),
                }
            });
        }
    }

    /// Runs `job` on a thread, starting in `first`; the job may report states
    /// while it runs, and its result is the final state.
    fn start_update_job(
        &self,
        ctx: &egui::Context,
        first: UpdateState,
        job: impl FnOnce(&dyn Fn(UpdateState)) -> UpdateState + Send + 'static,
    ) {
        *self.update.lock().unwrap_or_else(|e| e.into_inner()) = first;
        let shared = self.update.clone();
        let ctx = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("update".into())
            .spawn(move || {
                let set = |s: UpdateState| {
                    *shared.lock().unwrap_or_else(|e| e.into_inner()) = s;
                    ctx.request_repaint();
                };
                let last = job(&set);
                set(last);
            });
    }

    /// The recorder's state as a button that opens a menu: on and off, saving, and
    /// the settings.
    fn replay_controls(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let running = self.recorder.is_some();
        let visuals = ui.visuals();
        let (text, color) = match (running, &self.replay) {
            (false, _) => ("Replay off".to_owned(), visuals.weak_text_color()),
            (true, Some(recorder::State::Recording { game })) => (
                format!("\u{25cf} Replay \u{b7} {game}"),
                egui::Color32::from_rgb(235, 80, 70),
            ),
            (true, _) => (
                "\u{25cf} Replay \u{b7} waiting for a game".to_owned(),
                visuals.text_color(),
            ),
        };
        let length = REPLAY_LENGTHS
            .iter()
            .find(|(s, _)| *s == self.config.recorder.seconds)
            .map_or_else(
                || format!("{} seconds", self.config.recorder.seconds),
                |(_, l)| (*l).to_owned(),
            );
        let hint = if running {
            format!(
                "{} saves the last {length} of the game into the library",
                self.config.recorder.hotkey
            )
        } else {
            "Keeps the last minutes of the game you play, ready to save with a hotkey".to_owned()
        };

        let (mut toggle, mut save_now, mut changed) = (false, false, false);
        let settings = &mut self.config.recorder;
        let hotkey_text = &mut self.hotkey_text;
        let bookmark_text = &mut self.bookmark_text;
        let start_with_windows = &mut self.start_with_windows;
        let mut autostart_changed = false;
        ui.menu_button(egui::RichText::new(text).color(color), |ui| {
            if ui
                .button(if running { "Turn off" } else { "Turn on" })
                .clicked()
            {
                toggle = true;
                ui.close();
            }
            let save = egui::Button::new("Save replay now").shortcut_text(settings.hotkey.as_str());
            if ui.add_enabled(running, save).clicked() {
                save_now = true;
                ui.close();
            }
            ui.separator();
            ui.weak("Replay length");
            for &(secs, label) in REPLAY_LENGTHS {
                changed |= ui.radio_value(&mut settings.seconds, secs, label).changed();
            }
            ui.separator();
            ui.weak("Frame rate");
            ui.horizontal(|ui| {
                for fps in [30, 60, 120] {
                    changed |= ui
                        .radio_value(&mut settings.fps, fps, format!("{fps} fps"))
                        .changed();
                }
            });
            ui.weak("Codec");
            ui.horizontal(|ui| {
                use recorder::buffer::Codec;
                for codec in [Codec::H264, Codec::Hevc] {
                    changed |= ui
                        .radio_value(&mut settings.codec, codec, codec.label())
                        .on_hover_text(match codec {
                            Codec::H264 => "Plays everywhere",
                            Codec::Hevc => {
                                "Smaller files on GPUs that support it; some apps, browsers \
                                 and older devices cannot play it"
                            }
                        })
                        .changed();
                }
            });
            ui.separator();
            changed |= ui
                .checkbox(&mut settings.game_audio, Recorder::game_audio_label())
                .on_hover_text(if cfg!(target_os = "linux") {
                    "Everything playing on the default output; recording the game's                      sound alone is planned"
                } else {
                    "The game's process only"
                })
                .changed();
            changed |= ui
                .checkbox(&mut settings.microphone, "Microphone")
                .changed();
            let both = settings.game_audio && settings.microphone;
            changed |= ui
                .add_enabled(
                    both,
                    egui::Checkbox::new(&mut settings.separate_microphone, "  On its own track"),
                )
                .on_hover_text(
                    "A second audio track, so the editor can leave it out. \
                     Most players and chats play only the first (game) track",
                )
                .changed();
            changed |= ui
                .checkbox(&mut settings.save_sound, "Sound when saved")
                .changed();
            changed |= ui
                .checkbox(&mut settings.memory_buffer, "Keep the buffer in memory")
                .on_hover_text(format!(
                    "No video is written to disk while recording. Uses up to about {} \
                     of memory per game being recorded at this length",
                    memory_estimate(settings.seconds)
                ))
                .changed();
            changed |= ui
                .checkbox(&mut settings.run_in_tray, "Keep recording when closed")
                .on_hover_text(
                    "Closing the window leaves ReplayRack in the notification area; \
                     choose Exit there to quit",
                )
                .changed();
            if crate::autostart::supported() {
                autostart_changed = ui
                    .checkbox(start_with_windows, "Start with Windows")
                    .on_hover_text("Starts in the notification area when you sign in")
                    .changed();
            }
            ui.separator();
            ui.horizontal(|ui| {
                ui.label("Save hotkey");
                let edit = ui.add(egui::TextEdit::singleline(hotkey_text).desired_width(110.0));
                if edit.lost_focus() && hotkey_text.trim() != settings.hotkey {
                    settings.hotkey = hotkey_text.trim().to_owned();
                    changed = true;
                }
            });
            ui.horizontal(|ui| {
                ui.label("Bookmark hotkey");
                let edit = ui
                    .add(egui::TextEdit::singleline(bookmark_text).desired_width(110.0))
                    .on_hover_text(
                        "Marks the moment; saved replays get a chapter there. Empty: off",
                    );
                if edit.lost_focus() && bookmark_text.trim() != settings.bookmark_hotkey {
                    settings.bookmark_hotkey = bookmark_text.trim().to_owned();
                    changed = true;
                }
            });
        })
        .response
        .on_hover_text(hint);

        if autostart_changed {
            let on = self.start_with_windows;
            if let Err(e) = crate::autostart::set(on) {
                self.start_with_windows = !on;
                self.message = Some((
                    format!("Could not change starting with Windows: {e}"),
                    Instant::now(),
                ));
            }
        }
        if toggle {
            self.set_recorder(&ctx, !running);
        }
        if changed {
            self.recorder_changed();
        }
        if save_now {
            if let Some(r) = &self.recorder {
                r.save();
            }
        }
    }
}

/// The frame, input and exit hooks called by the runner.
impl App {
    /// Draws one frame.
    pub fn show(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if ctx.cumulative_frame_nr() == 0 {
            trace("first frame");
        }
        self.drain_events();

        if self.view_dirty {
            let stars = self.stars.lock().unwrap();
            self.state.starred = if stars.is_empty() {
                Default::default()
            } else {
                self.index
                    .clips
                    .iter()
                    .filter(|c| stars.contains(&c.path))
                    .map(|c| c.id)
                    .collect()
            };
            drop(stars);
            let only = self.starred_only.then_some(&self.state.starred);
            self.view =
                search::build_view(&self.index.clips, &self.state.query, self.config.sort, only);
            self.view_dirty = false;
        }

        // While the editor is open, the grid stays drawn behind its backdrop but
        // takes no input: keys go to the editor, the backdrop takes the pointer.
        let editing = self.editor.as_ref().is_some_and(Editor::is_open);
        // Before the keys: Esc clears the search there.
        let query_before = self.state.query.clone();
        let mut actions = if editing {
            Vec::new()
        } else {
            keys::handle(
                &ctx,
                &self.view,
                &self.index,
                &mut self.state,
                &self.collapsed,
            )
        };

        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(6.0);
            self.top_bar(ui);
            ui.add_space(6.0);
        });

        if let Some(editor) = &mut self.editor {
            // Saves that continue after the editor was closed.
            let (done, running) = editor.poll_background();
            for result in done {
                let msg = match result {
                    Ok(path) => format!("Saved \u{201c}{}\u{201d}", file_name(&path)),
                    Err(e) => format!("The cut was not saved: {e}"),
                };
                self.message = Some((msg, Instant::now()));
            }
            if let Some(p) = running {
                let msg = format!("Saving the cut\u{2026} {:.0} %", p * 100.0);
                self.message = Some((msg, Instant::now()));
            }
        }
        self.poll_exports();
        if let Some((msg, at)) = &self.message {
            if at.elapsed() < Duration::from_secs(8) {
                let msg = msg.clone();
                egui::Panel::bottom("status").show(ui, |ui| ui.label(msg));
                ctx.request_repaint_after(Duration::from_secs(8));
            } else {
                self.message = None;
            }
        }

        egui::CentralPanel::default().show(ui, |ui| {
            if self.config.roots.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label("Enter a library folder above and press Enter (Ctrl+L).");
                });
            } else if self.index.clips.is_empty() {
                ui.centered_and_justified(|ui| ui.weak("No clips found yet."));
            } else if self.starred_only && self.state.starred.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.weak("No starred clips. Right-click a clip and choose Star.")
                });
            } else {
                actions.extend(self.grid.show(
                    ui,
                    &self.index,
                    &self.view,
                    &mut self.state,
                    &self.collapsed,
                ));
            }
        });

        if self.state.query != query_before {
            self.view_dirty = true;
        }
        if editing {
            // Only thumbnail priority; the backdrop blocks everything else.
            actions.retain(|a| matches!(a, UiAction::Visible(_)));
        }
        for action in actions {
            self.perform(&ctx, action);
        }
        if self.editor.as_ref().is_some_and(Editor::is_open) {
            self.show_editor(ui);
        }
        self.save_cache_if_due();
        self.config.window = native::capture(&ctx, self.config.window);
        if self.cache_dirty {
            ctx.request_repaint_after(CACHE_SAVE_INTERVAL);
        }
    }

    fn show_editor(&mut self, ui: &mut egui::Ui) {
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        let editing = editor.clip_id();
        // The clip may have been deleted or renamed while open.
        if editing.is_some_and(|id| self.index.get(id).is_none()) {
            editor.close();
            self.message = Some((
                "The clip is no longer in the library".into(),
                Instant::now(),
            ));
            return;
        }
        let mut mode_changed = false;
        for event in editor.show(ui) {
            match event {
                EditorEvent::Close => {
                    editor.close();
                    // Back to the grid as it was: same selection and scroll position.
                    ui.ctx().request_repaint();
                }
                EditorEvent::ModeChanged(mode) => {
                    self.config.save_mode = mode;
                    mode_changed = true;
                }
                EditorEvent::Saved(_) => {}
            }
        }
        if mode_changed {
            self.save_config();
        }
    }

    /// Where the editor's video window goes, if open (physical pixels).
    pub fn child_window(&self) -> Option<ChildRect> {
        self.editor.as_ref().and_then(Editor::video_rect)
    }

    pub fn child_window_created(&mut self, handle: Option<u64>) {
        if let Some(editor) = &mut self.editor {
            editor.set_window(handle);
        }
    }

    /// Adjusts raw input before egui sees it.
    pub fn filter_input(&mut self, raw_input: &mut egui::RawInput) {
        if let Some(editor) = &mut self.editor {
            editor.filter_input(raw_input);
        }
        // The wheel setting may have changed while another app had focus.
        if raw_input.events.contains(&egui::Event::WindowFocused(true)) {
            self.wheel_step = WheelStep::from_system();
        }
        native::rewrite_wheel(&mut raw_input.events, self.wheel_step);
    }

    /// Saves the index and settings before the process exits. `viewport` is the
    /// window as it is now, which may have moved or resized since the last frame.
    pub fn shutdown(&mut self, viewport: &egui::ViewportInfo) {
        if let Some(editor) = &mut self.editor {
            editor.shutdown();
        }
        self.config.window = native::capture_viewport(viewport, self.config.window);
        self.library.save(self.index.clips.clone());
        self.library.flush(Duration::from_secs(2));
        if let Err(e) = self.config.save() {
            eprintln!("config save: {e}");
        }
    }

    /// While the recorder runs (and the setting allows), the tray icon that keeps
    /// it going with the window closed.
    pub fn tray(&self) -> Option<crate::tray::TrayInfo> {
        if self.recorder.is_none() || !self.config.recorder.run_in_tray {
            return None;
        }
        let game = match &self.replay {
            Some(recorder::State::Recording { game }) => Some(game.as_str()),
            _ => None,
        };
        Some(crate::tray::TrayInfo {
            tooltip: match game {
                Some(game) => format!("ReplayRack \u{b7} Recording {game}"),
                None => "ReplayRack \u{b7} Waiting for a game".to_owned(),
            },
            can_save: game.is_some(),
        })
    }

    /// Reports exports for Discord: progress while running; when done, the new
    /// file goes on the clipboard, ready to paste into a chat.
    fn poll_exports(&mut self) {
        let mut running = None;
        let mut message = None;
        self.exports.retain(|(name, saving)| match saving.poll() {
            None => {
                running = Some((name.clone(), saving.progress()));
                true
            }
            Some(Ok(path)) => {
                let mb = std::fs::metadata(&path).map_or(0, |m| m.len()) as f64 / 1e6;
                let new = file_name(&path);
                message = Some(match crate::clipboard::copy_files(std::slice::from_ref(&path)) {
                    Ok(()) => format!(
                        "Exported \u{201c}{new}\u{201d} ({mb:.1} MB) and copied; paste it into Discord"
                    ),
                    Err(_) => format!("Exported \u{201c}{new}\u{201d} ({mb:.1} MB)"),
                });
                false
            }
            Some(Err(e)) => {
                message = Some(format!("{name} was not exported: {e}"));
                false
            }
        });
        if let Some((name, p)) = running {
            message = Some(format!(
                "Exporting {name} for Discord\u{2026} {:.0} %",
                p * 100.0
            ));
        }
        if let Some(msg) = message {
            self.message = Some((msg, Instant::now()));
        }
    }

    /// The clips on screen, in order (for tests).
    #[doc(hidden)]
    pub fn shown(&self) -> Vec<PathBuf> {
        crate::ui::screen_order(&self.view, &self.index, &self.collapsed)
            .into_iter()
            .filter_map(|id| self.path_of(id))
            .collect()
    }

    /// The selected clips (for tests).
    #[doc(hidden)]
    pub fn selected(&self) -> Vec<PathBuf> {
        self.state
            .targets()
            .into_iter()
            .filter_map(|id| self.path_of(id))
            .collect()
    }

    pub fn take_notice(&mut self) -> Option<(String, String)> {
        self.notice.take()
    }

    pub fn tray_save(&mut self) {
        if let Some(r) = &self.recorder {
            r.save();
        }
    }

    /// The window went into the tray: nothing should keep playing in it.
    pub fn hidden(&mut self) {
        if let Some(editor) = &mut self.editor {
            if editor.is_open() {
                editor.close();
            }
        }
    }

    /// Takes in worker results while the window is hidden.
    pub fn background(&mut self) {
        self.drain_events();
        self.save_cache_if_due();
    }
}

/// Owns the library thread: cache load, watcher, rescans and cache saves.
struct Library {
    tx: Sender<LibCommand>,
    generation: Arc<AtomicU64>,
    done: Receiver<()>,
}

enum LibCommand {
    Load {
        roots: Vec<PathBuf>,
        from_cache: bool,
        generation: u64,
    },
    Save(Vec<Clip>),
    Flush,
}

impl Library {
    fn new(cache_path: PathBuf, events: Sender<LibEvent>) -> Self {
        let (tx, rx) = unbounded::<LibCommand>();
        let (done_tx, done) = unbounded();
        let generation = Arc::new(AtomicU64::new(0));
        let current = generation.clone();
        let watcher: Arc<Mutex<Option<watch::WatchHandle>>> = Arc::default();
        std::thread::Builder::new()
            .name("library".into())
            .spawn(move || {
                for cmd in rx {
                    match cmd {
                        LibCommand::Load {
                            roots,
                            from_cache,
                            generation,
                        } => {
                            let live = || current.load(Ordering::SeqCst) == generation;
                            *watcher.lock().unwrap() = None;
                            if roots.is_empty() {
                                let _ = events.send(LibEvent::Scanned(Vec::new()));
                                continue;
                            }
                            if from_cache {
                                if let Ok(mut clips) = cache::load(&cache_path) {
                                    clips.retain(|c| roots.iter().any(|r| c.path.starts_with(r)));
                                    let _ = events.send(LibEvent::Scanned(clips));
                                }
                            }
                            match watch::spawn(roots.clone(), events.clone()) {
                                Ok(handle) if live() => *watcher.lock().unwrap() = Some(handle),
                                Ok(_) => continue,
                                Err(e) => eprintln!("watcher: {e}"),
                            }
                            let clips = scan::scan(&roots);
                            if live() {
                                let _ = events.send(LibEvent::Scanned(clips));
                            }
                        }
                        LibCommand::Save(clips) => {
                            if let Err(e) = cache::save(&cache_path, &clips) {
                                eprintln!("cache save: {e}");
                            }
                        }
                        LibCommand::Flush => {
                            let _ = done_tx.send(());
                        }
                    }
                }
            })
            .expect("spawn library thread");
        Self {
            tx,
            generation,
            done,
        }
    }

    fn load(&self, roots: Vec<PathBuf>, from_cache: bool) {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.tx.send(LibCommand::Load {
            roots,
            from_cache,
            generation,
        });
    }

    fn save(&self, clips: Vec<Clip>) {
        let _ = self.tx.send(LibCommand::Save(clips));
    }

    /// Waits up to `timeout` for queued commands to finish.
    fn flush(&self, timeout: Duration) {
        if self.tx.send(LibCommand::Flush).is_ok() {
            let _ = self.done.recv_timeout(timeout);
        }
    }
}

/// Spawns a thread that runs `f` for every item sent to the returned sender.
fn spawn_queue<T: Send + 'static>(name: &str, mut f: impl FnMut(T) + Send + 'static) -> Sender<T> {
    let (tx, rx) = unbounded::<T>();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || rx.into_iter().for_each(&mut f))
        .expect("spawn worker thread");
    tx
}

/// Process start, set by `main`; used by the `REPLAYRACK_TRACE` timing output.
pub static STARTED: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Prints `what` with the time since start when `REPLAYRACK_TRACE` is set.
pub fn trace(what: &str) {
    if std::env::var_os("REPLAYRACK_TRACE").is_some() {
        if let Some(start) = STARTED.get() {
            eprintln!(
                "[{:>7.1} ms] {what}",
                start.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
}

fn job_for(clip: &Clip) -> Option<Job> {
    let need_meta = clip.duration_ms.is_none();
    let need_thumb = matches!(clip.thumb, ThumbState::None | ThumbState::Pending);
    (need_meta || need_thumb).then(|| Job {
        id: clip.id,
        path: clip.path.clone(),
        size: clip.size,
        mtime: clip.mtime,
        need_meta,
        need_thumb,
    })
}

/// Starts the recorder with the current settings; replays go to the first library
/// folder.
fn start_recorder(config: &Config, ctx: &egui::Context) -> Option<Recorder> {
    Recorder::start(
        config.recorder.clone(),
        config.roots.first().cloned(),
        config::cache_dir().join("replay"),
        ctx.clone(),
    )
}

fn search_id() -> egui::Id {
    egui::Id::unique("replayrack-search")
}

fn roots_id() -> egui::Id {
    egui::Id::unique("replayrack-roots")
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The most memory a replay buffer of `seconds` takes, as text: at 40 Mbit/s,
/// the most measured in busy scenes, with the segments kept beyond the length.
fn memory_estimate(seconds: u32) -> String {
    let mb = f64::from(recorder::buffer::wrap(seconds)) * 5.0;
    if mb < 1000.0 {
        format!("{} MB", (mb / 10.0).round() * 10.0)
    } else {
        format!("{:.1} GB", mb / 1000.0)
    }
}

fn join_roots(roots: &[PathBuf]) -> String {
    roots
        .iter()
        .map(|r| r.display().to_string())
        .collect::<Vec<_>>()
        .join("; ")
}

fn parse_roots(text: &str) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for part in text.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        let path = PathBuf::from(part.trim_matches('"'));
        if !roots.contains(&path) {
            roots.push(path);
        }
    }
    roots
}

/// Validates a new file name. Returns `None` when nothing changes. The original
/// extension is kept when the new name has no video extension, so the clip stays
/// in the library.
fn rename_target(path: &Path, new_name: &str) -> Result<Option<PathBuf>, &'static str> {
    let name = new_name.trim();
    if name.is_empty() {
        return Err("The name cannot be empty");
    }
    if name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|']) || name == "." || name == ".."
    {
        return Err("The name contains characters that are not allowed");
    }
    let mut name = name.to_owned();
    if !is_video(Path::new(&name)) {
        if let Some(ext) = path.extension() {
            name = format!("{name}.{}", ext.to_string_lossy());
        }
    }
    let target = path.with_file_name(&name);
    Ok((target != path).then_some(target))
}

fn reveal(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
            .map(drop)
    }
    #[cfg(not(windows))]
    {
        let dir = path.parent().unwrap_or(path);
        std::process::Command::new("xdg-open")
            .arg(dir)
            .spawn()
            .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Moves a file to the real Recycle Bin.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn trash_waits_for_a_file_held_open() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("clip.mp4");
        std::fs::write(&clip, b"clip").unwrap();
        // Held as ffmpeg holds its input: others may read, not delete.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&clip)
            .unwrap();
        assert!(trash::delete(&clip).is_err());
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            drop(held);
        });
        trash_retrying(std::slice::from_ref(&clip)).unwrap();
        assert!(!clip.exists());
        release.join().unwrap();
    }

    #[test]
    fn roots_are_split_trimmed_and_deduplicated() {
        assert_eq!(
            parse_roots(" a ; \"b c\";;a "),
            vec![PathBuf::from("a"), PathBuf::from("b c")]
        );
        assert!(parse_roots("  ").is_empty());
    }

    #[test]
    fn memory_estimates() {
        assert_eq!(memory_estimate(30), "250 MB");
        assert_eq!(memory_estimate(300), "1.6 GB");
    }

    #[test]
    fn rename_keeps_extension_and_rejects_bad_names() {
        let p = Path::new("dir").join("clip.mp4");
        assert_eq!(
            rename_target(&p, "best"),
            Ok(Some(Path::new("dir").join("best.mp4")))
        );
        assert_eq!(
            rename_target(&p, "best.mkv"),
            Ok(Some(Path::new("dir").join("best.mkv")))
        );
        assert_eq!(rename_target(&p, " clip.mp4 "), Ok(None));
        assert!(rename_target(&p, "").is_err());
        assert!(rename_target(&p, "a/b").is_err());
    }

    #[test]
    fn jobs_only_for_missing_data() {
        let mut c = Clip {
            id: 1,
            path: PathBuf::from("a.mp4"),
            group: Arc::from("G"),
            size: 1,
            mtime: 1,
            duration_ms: Some(5),
            thumb: ThumbState::Ready(PathBuf::from("t.webp")),
            is_new: false,
        };
        assert!(job_for(&c).is_none());
        c.thumb = ThumbState::Failed;
        assert!(job_for(&c).is_none());
        c.duration_ms = None;
        let job = job_for(&c).unwrap();
        assert!(job.need_meta && !job.need_thumb);
    }
}
