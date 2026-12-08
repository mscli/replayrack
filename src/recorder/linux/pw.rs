//! The game's own sound through PipeWire. ffmpeg records the monitor of a null
//! sink made for the recording (`replayrack-game`), and this module links into
//! that sink what should be heard: the game's output streams (found by its
//! process tree or program name), or the default output's monitor while the game
//! has none. The graph is followed through `pw-dump -m`, which prints every
//! change as JSON (no polling), and links are made with `pw-link`.
//!
//! Without PipeWire (or its tools) nothing here runs and ffmpeg records the
//! default output's monitor, as before.

use super::buffer::{DEFAULT_MONITOR, MIC_STREAM};
use super::game;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The null sink ffmpeg records; its monitor is `replayrack-game.monitor`.
const SINK: &str = "replayrack-game";
/// Health ticks a sound source may be missing before it counts as gone.
const GONE_TICKS: u32 = 2;

/// A batch of graph changes, as `pw-dump -m` prints them.
pub type Batch = Vec<Value>;

/// Follows the PipeWire graph in a thread: each change batch goes to `send`,
/// then `wake` is poked.
pub struct Monitor {
    child: Child,
}

impl Monitor {
    pub fn start(
        send: impl Fn(Batch) + Send + 'static,
        wake: Arc<Mutex<UnixStream>>,
    ) -> Option<Self> {
        let mut child = quiet(Command::new("pw-dump").arg("-m"))
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let stdout = child.stdout.take()?;
        std::thread::Builder::new()
            .name("pipewire-graph".into())
            .spawn(move || {
                let reader = std::io::BufReader::new(stdout);
                for batch in serde_json::Deserializer::from_reader(reader).into_iter::<Batch>() {
                    let Ok(batch) = batch else { break };
                    send(batch);
                    if let Ok(mut w) = wake.lock() {
                        let _ = w.write_all(&[1]);
                    }
                }
            })
            .ok()?;
        Some(Self { child })
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn quiet(cmd: &mut Command) -> &mut Command {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
}

#[derive(Debug, Default, Clone, PartialEq)]
struct Node {
    class: String,
    name: String,
    pid: Option<u32>,
    binary: String,
    media_name: String,
}

#[derive(Debug, Default, Clone, PartialEq)]
struct Port {
    node: u32,
    output: bool,
    channel: String,
    monitor: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Link {
    out_node: u32,
    out_port: u32,
    in_node: u32,
    in_port: u32,
}

/// What the graph holds, as far as the recorder cares.
#[derive(Debug, Default)]
struct Graph {
    nodes: HashMap<u32, Node>,
    ports: HashMap<u32, Port>,
    links: HashMap<u32, Link>,
    default_sink: Option<String>,
    default_source: Option<String>,
}

fn str_of(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn id_of(v: &Value, key: &str) -> Option<u32> {
    v.get(key)?.as_u64().map(|n| n as u32)
}

impl Graph {
    fn apply(&mut self, batch: &[Value]) {
        for object in batch {
            let Some(id) = id_of(object, "id") else {
                continue;
            };
            let kind = str_of(object, "type");
            let Some(info) = object.get("info").filter(|i| !i.is_null()) else {
                self.nodes.remove(&id);
                self.ports.remove(&id);
                self.links.remove(&id);
                continue;
            };
            let props = info.get("props").cloned().unwrap_or(Value::Null);
            match kind.as_str() {
                "PipeWire:Interface:Node" => {
                    self.nodes.insert(
                        id,
                        Node {
                            class: str_of(&props, "media.class"),
                            name: str_of(&props, "node.name"),
                            pid: str_of(&props, "application.process.id").parse().ok(),
                            binary: str_of(&props, "application.process.binary").to_lowercase(),
                            media_name: str_of(&props, "media.name"),
                        },
                    );
                }
                "PipeWire:Interface:Port" => {
                    let Some(node) = id_of(&props, "node.id") else {
                        continue;
                    };
                    self.ports.insert(
                        id,
                        Port {
                            node,
                            output: str_of(info, "direction") == "output",
                            channel: str_of(&props, "audio.channel"),
                            monitor: str_of(&props, "port.monitor") == "true",
                        },
                    );
                }
                "PipeWire:Interface:Link" => {
                    let link = (|| {
                        Some(Link {
                            out_node: id_of(info, "output-node-id")?,
                            out_port: id_of(info, "output-port-id")?,
                            in_node: id_of(info, "input-node-id")?,
                            in_port: id_of(info, "input-port-id")?,
                        })
                    })();
                    if let Some(link) = link {
                        self.links.insert(id, link);
                    }
                }
                "PipeWire:Interface:Metadata" => {
                    if str_of(&props, "metadata.name") != "default" {
                        continue;
                    }
                    if let Some(entries) = object.get("metadata").and_then(Value::as_array) {
                        for e in entries {
                            let key = str_of(e, "key");
                            let name = e.get("value").map(|v| str_of(v, "name"));
                            match key.as_str() {
                                "default.audio.sink" => self.default_sink = name,
                                "default.audio.source" => self.default_source = name,
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn node_named(&self, name: &str) -> Option<u32> {
        self.nodes
            .iter()
            .find(|(_, n)| n.name == name)
            .map(|(id, _)| *id)
    }

    /// Output streams of the game: by process tree, else by program name.
    fn game_nodes(&self, game: &GameId, tree: &HashSet<u32>) -> Vec<u32> {
        self.nodes
            .iter()
            .filter(|(_, n)| n.class == "Stream/Output/Audio")
            .filter(|(_, n)| {
                n.pid.is_some_and(|p| tree.contains(&p))
                    || (!game.file.is_empty()
                        && !n.binary.is_empty()
                        && (n.binary == game.file || n.binary == game.stem()))
            })
            .map(|(id, _)| *id)
            .collect()
    }

    fn ports_of(&self, node: u32, output: bool) -> Vec<(u32, &Port)> {
        let mut ports: Vec<_> = self
            .ports
            .iter()
            .filter(|(_, p)| p.node == node && p.output == output)
            .map(|(id, p)| (*id, p))
            .collect();
        ports.sort_by_key(|(id, _)| *id);
        ports
    }

    fn links_into(&self, node: u32) -> Vec<(u32, Link)> {
        self.links
            .iter()
            .filter(|(_, l)| l.in_node == node)
            .map(|(id, l)| (*id, *l))
            .collect()
    }
}

/// The game whose sound is wanted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameId {
    pub pid: u32,
    /// Its program's file name, lower case (`game.exe`), or empty.
    pub file: String,
}

impl GameId {
    fn stem(&self) -> String {
        self.file
            .strip_suffix(".exe")
            .unwrap_or(&self.file)
            .to_owned()
    }
}

/// One recording's sound sources.
struct Capture {
    ffmpeg: u32,
    game: Option<GameId>,
    microphone: bool,
    /// The game's streams were linked at some point.
    had_game: bool,
    /// Ticks in a row without a game stream, after having had one.
    game_missing: u32,
    game_reported: bool,
    /// The microphone stream had links at some point.
    had_mic: bool,
    mic_missing: u32,
    mic_reported: bool,
}

/// Decides what feeds the recording's sink, and watches the microphone.
pub struct Audio {
    graph: Graph,
    /// The null sink's module in pipewire-pulse, to unload.
    module: Option<String>,
    capture: Option<Capture>,
    /// The process tree of the game, refreshed when streams appear.
    tree: HashSet<u32>,
    tree_at: Option<Instant>,
    available: bool,
}

impl Audio {
    pub fn new() -> Self {
        Self {
            graph: Graph::default(),
            module: None,
            capture: None,
            tree: HashSet::new(),
            tree_at: None,
            available: pipewire_present(),
        }
    }

    /// The device ffmpeg records the game's sound from: the recording's own
    /// sink's monitor with PipeWire, the default output's monitor without.
    pub fn game_device(&mut self) -> String {
        if !self.available {
            return DEFAULT_MONITOR.into();
        }
        if self.module.is_none() {
            // A sink left behind by a run that ended abruptly.
            if let Ok(out) = Command::new("pactl")
                .args(["list", "short", "modules"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
            {
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    if line.contains(&format!("sink_name={SINK}")) {
                        if let Some(index) = line.split_whitespace().next() {
                            let _ = quiet(Command::new("pactl").args(["unload-module", index]))
                                .status();
                        }
                    }
                }
            }
            let out = Command::new("pactl")
                .args([
                    "load-module",
                    "module-null-sink",
                    &format!("sink_name={SINK}"),
                    "rate=48000",
                    "channels=2",
                    "sink_properties=device.description=ReplayRack",
                ])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output();
            let index = out
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .filter(|s| !s.is_empty());
            self.module = index;
        }
        match &self.module {
            Some(_) => format!("{SINK}.monitor"),
            None => DEFAULT_MONITOR.into(),
        }
    }

    /// ffmpeg started: from now on its sink is fed, and its streams watched.
    pub fn start(&mut self, ffmpeg: u32, game: Option<GameId>, microphone: bool) {
        self.capture = Some(Capture {
            ffmpeg,
            game,
            microphone,
            had_game: false,
            game_missing: 0,
            game_reported: false,
            had_mic: false,
            mic_missing: 0,
            mic_reported: false,
        });
        self.tree_at = None;
        self.reconcile();
    }

    pub fn stop(&mut self) {
        self.capture = None;
        if self.module.is_some() {
            self.unlink_all();
        }
    }

    /// Graph changes arrived; returns what the user should hear about.
    pub fn apply(&mut self, batch: &Batch) -> Vec<String> {
        self.graph.apply(batch);
        if self.capture.is_some() {
            self.reconcile();
        }
        Vec::new()
    }

    /// Once a second: notices sources that went missing.
    pub fn tick(&mut self) -> Vec<String> {
        let mut messages = Vec::new();
        let Some(c) = &mut self.capture else {
            return messages;
        };
        if self.module.is_none() {
            return messages;
        }
        // The game's sound.
        let tree = tree_of(
            c.game.as_ref().map(|g| g.pid),
            &mut self.tree,
            &mut self.tree_at,
        );
        let game_nodes = c
            .game
            .as_ref()
            .map(|g| self.graph.game_nodes(g, tree))
            .unwrap_or_default();
        if !game_nodes.is_empty() {
            c.had_game = true;
            c.game_missing = 0;
        } else if c.had_game && c.game.as_ref().is_some_and(|g| game::running(g.pid)) {
            c.game_missing += 1;
            if c.game_missing == GONE_TICKS && !c.game_reported {
                c.game_reported = true;
                messages.push(
                    "The game's sound stream ended; recording the desktop's sound instead".into(),
                );
            }
        }
        // The microphone.
        if c.microphone {
            let mic = self.graph.nodes.iter().find(|(_, n)| {
                n.class == "Stream/Input/Audio"
                    && n.pid == Some(c.ffmpeg)
                    && n.media_name == MIC_STREAM
            });
            let linked = mic.is_some_and(|(id, _)| !self.graph.links_into(*id).is_empty());
            if linked {
                c.had_mic = true;
                c.mic_missing = 0;
                c.mic_reported = false;
            } else if c.had_mic {
                c.mic_missing += 1;
                if c.mic_missing == GONE_TICKS && !c.mic_reported {
                    c.mic_reported = true;
                    messages.push(
                        "The microphone went away; the recording's microphone track is silent until it is back"
                            .into(),
                    );
                }
            }
        }
        self.reconcile();
        messages
    }

    /// Makes the links into the recording's sink match what should be heard.
    fn reconcile(&mut self) {
        let Some(c) = &self.capture else {
            return;
        };
        if self.module.is_none() {
            return;
        }
        let Some(sink) = self.graph.node_named(SINK) else {
            return;
        };
        let tree = tree_of(
            c.game.as_ref().map(|g| g.pid),
            &mut self.tree,
            &mut self.tree_at,
        );
        let mut sources: Vec<u32> = c
            .game
            .as_ref()
            .map(|g| self.graph.game_nodes(g, tree))
            .unwrap_or_default();
        let game_found = !sources.is_empty();
        if !game_found {
            // Everything that plays, through the default output's monitor.
            if let Some(d) = self
                .graph
                .default_sink
                .as_deref()
                .and_then(|n| self.graph.node_named(n))
                .filter(|&d| d != sink)
            {
                sources.push(d);
            }
        }
        let inputs = self.graph.ports_of(sink, false);
        let mut wanted: Vec<(u32, u32)> = Vec::new();
        for &s in &sources {
            for (pid, p) in self.graph.ports_of(s, true) {
                if !game_found && !p.monitor {
                    continue;
                }
                let matching: Vec<u32> = inputs
                    .iter()
                    .filter(|(_, i)| i.channel == p.channel)
                    .map(|(id, _)| *id)
                    .collect();
                if matching.is_empty() {
                    // Mono or an unusual channel: into both sides.
                    wanted.extend(inputs.iter().map(|(id, _)| (pid, *id)));
                } else {
                    wanted.extend(matching.into_iter().map(|id| (pid, id)));
                }
            }
        }
        let current = self.graph.links_into(sink);
        for (id, l) in &current {
            if !wanted.contains(&(l.out_port, l.in_port)) {
                let _ = quiet(Command::new("pw-link").args(["-d", &id.to_string()])).status();
            }
        }
        for (out, inp) in wanted {
            if !current
                .iter()
                .any(|(_, l)| l.out_port == out && l.in_port == inp)
            {
                let _ = quiet(Command::new("pw-link").args([out.to_string(), inp.to_string()]))
                    .status();
            }
        }
    }

    fn unlink_all(&mut self) {
        let Some(sink) = self.graph.node_named(SINK) else {
            return;
        };
        for (id, _) in self.graph.links_into(sink) {
            let _ = quiet(Command::new("pw-link").args(["-d", &id.to_string()])).status();
        }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        if let Some(index) = self.module.take() {
            let _ = quiet(Command::new("pactl").args(["unload-module", &index])).status();
        }
    }
}

/// Whether the sound server is PipeWire (with its PulseAudio side, which
/// ffmpeg records through, and `pw-link`).
fn pipewire_present() -> bool {
    let server = Command::new("pactl")
        .arg("info")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    server.contains("PipeWire")
        && Command::new("pw-link")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

/// The game's process and its descendants, refreshed every few seconds.
fn tree_of<'a>(
    pid: Option<u32>,
    tree: &'a mut HashSet<u32>,
    at: &'a mut Option<Instant>,
) -> &'a HashSet<u32> {
    let stale = at.is_none_or(|t| t.elapsed() > Duration::from_secs(3));
    if stale {
        *tree = pid.map(descendants).unwrap_or_default();
        *at = Some(Instant::now());
    }
    tree
}

/// `root` and every process below it.
pub fn descendants(root: u32) -> HashSet<u32> {
    let mut parents: HashMap<u32, u32> = HashMap::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for entry in dir.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            // The parent is the second field after the bracketed name.
            if let Some(ppid) = stat
                .rsplit(')')
                .next()
                .and_then(|rest| rest.split_whitespace().nth(1))
                .and_then(|p| p.parse().ok())
            {
                parents.insert(pid, ppid);
            }
        }
    }
    let mut set = HashSet::from([root]);
    loop {
        let before = set.len();
        for (pid, ppid) in &parents {
            if set.contains(ppid) {
                set.insert(*pid);
            }
        }
        if set.len() == before {
            break;
        }
    }
    set
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn graph() -> Graph {
        let mut g = Graph::default();
        g.apply(&[
            json!({"id": 1, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Audio/Sink", "node.name": "speakers"}}}),
            json!({"id": 2, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Audio/Sink", "node.name": SINK}}}),
            json!({"id": 3, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Stream/Output/Audio", "node.name": "game", "application.process.id": "4242", "application.process.binary": "Game.exe"}}}),
            json!({"id": 10, "type": "PipeWire:Interface:Port", "info": {"direction": "output", "props": {"node.id": 1, "audio.channel": "FL", "port.monitor": "true"}}}),
            json!({"id": 11, "type": "PipeWire:Interface:Port", "info": {"direction": "output", "props": {"node.id": 1, "audio.channel": "FR", "port.monitor": "true"}}}),
            json!({"id": 12, "type": "PipeWire:Interface:Port", "info": {"direction": "input", "props": {"node.id": 2, "audio.channel": "FL"}}}),
            json!({"id": 13, "type": "PipeWire:Interface:Port", "info": {"direction": "input", "props": {"node.id": 2, "audio.channel": "FR"}}}),
            json!({"id": 14, "type": "PipeWire:Interface:Port", "info": {"direction": "output", "props": {"node.id": 3, "audio.channel": "MONO"}}}),
            json!({"id": 20, "type": "PipeWire:Interface:Link", "info": {"output-node-id": 3, "output-port-id": 14, "input-node-id": 1, "input-port-id": 99}}),
            json!({"id": 0, "type": "PipeWire:Interface:Metadata", "info": {"props": {"metadata.name": "default"}}, "metadata": [{"key": "default.audio.sink", "value": {"name": "speakers"}}, {"key": "default.audio.source", "value": {"name": "mic"}}]}),
        ]);
        g
    }

    #[test]
    fn graph_follows_the_dump() {
        let mut g = graph();
        assert_eq!(g.node_named(SINK), Some(2));
        assert_eq!(g.default_sink.as_deref(), Some("speakers"));
        assert_eq!(g.default_source.as_deref(), Some("mic"));
        assert_eq!(g.ports_of(2, false).len(), 2);
        assert!(g.ports_of(1, true).iter().all(|(_, p)| p.monitor));
        assert_eq!(g.links_into(1).len(), 1);
        let game = GameId {
            pid: 4242,
            file: "game.exe".into(),
        };
        assert_eq!(g.game_nodes(&game, &HashSet::from([4242])), vec![3]);
        // By program name when the process tree does not reach it.
        assert_eq!(g.game_nodes(&game, &HashSet::from([1])), vec![3]);
        let other = GameId {
            pid: 1,
            file: "other".into(),
        };
        assert!(g.game_nodes(&other, &HashSet::from([1])).is_empty());
        // Removal.
        g.apply(&[
            json!({"id": 3, "info": null}),
            json!({"id": 20, "info": null}),
        ]);
        assert!(!g.nodes.contains_key(&3) && g.links.is_empty());
    }

    #[test]
    fn own_process_tree() {
        let tree = descendants(std::process::id());
        assert!(tree.contains(&std::process::id()));
        assert!(!descendants(u32::MAX - 1).contains(&1));
    }
}
