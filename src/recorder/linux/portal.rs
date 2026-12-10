//! The desktop portals the Wayland recorder uses, over D-Bus: ScreenCast for the
//! screen (a PipeWire stream of the monitor or window the user picks, remembered
//! with a restore token so the picker shows once) and GlobalShortcuts for the
//! hotkeys (KDE Plasma, GNOME 48 and newer).
//!
//! Each portal call returns a Request object whose `Response` signal carries the
//! result; the signal is subscribed to before the call, as the portal
//! documentation asks.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use zbus::blocking::{Connection, MessageIterator, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{message::Type, MatchRule};

const DESTINATION: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const SCREEN_CAST: &str = "org.freedesktop.portal.ScreenCast";
const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";
const REQUEST: &str = "org.freedesktop.portal.Request";
const SESSION: &str = "org.freedesktop.portal.Session";

/// Monitor and window sources (`AvailableSourceTypes` bits).
const MONITOR: u32 = 1;
const WINDOW: u32 = 2;
/// Cursor hidden in the stream.
const CURSOR_HIDDEN: u32 = 1;
/// The choice is remembered until the user revokes it.
const PERSIST_UNTIL_REVOKED: u32 = 2;

/// Where the ScreenCast restore token lives: next to the replay buffer.
pub fn token_path(cache: &Path) -> PathBuf {
    cache
        .parent()
        .unwrap_or(cache)
        .join("screencast-restore.token")
}

/// The sender name as portal handle paths spell it.
fn sender_token(conn: &Connection) -> String {
    conn.unique_name()
        .map(|n| n.trim_start_matches(':').replace('.', "_"))
        .unwrap_or_default()
}

fn next_token() -> String {
    static N: AtomicU32 = AtomicU32::new(1);
    format!("rr{}", N.fetch_add(1, Ordering::Relaxed))
}

type Results = HashMap<String, OwnedValue>;
type Options<'a> = HashMap<&'a str, Value<'a>>;

/// Calls a portal method whose result arrives as a `Response` signal on the
/// request handle. `call` makes the call with the options dictionary completed
/// by the handle token.
fn request(
    conn: &Connection,
    interface: &str,
    method: &str,
    mut options: Options<'_>,
    call: impl FnOnce(&Proxy<'_>, Options<'_>) -> zbus::Result<zbus::message::Message>,
) -> Result<Results, String> {
    let token = next_token();
    let handle = format!("{PATH}/request/{}/{token}", sender_token(conn));
    options.insert("handle_token", Value::from(token.clone()));
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(REQUEST)
        .and_then(|b| b.member("Response"))
        .and_then(|b| b.path(handle.as_str()))
        .map_err(|e| e.to_string())?
        .build();
    let mut responses =
        MessageIterator::for_match_rule(rule, conn, None).map_err(|e| e.to_string())?;
    let proxy = Proxy::new(conn, DESTINATION, PATH, interface).map_err(|e| e.to_string())?;
    // The method's own reply names the request; the result comes as a signal.
    call(&proxy, options).map_err(|e| format!("{method}: {}", portal_error(&e)))?;
    let msg = responses
        .next()
        .ok_or_else(|| format!("{method}: no response"))?
        .map_err(|e| e.to_string())?;
    let (code, results): (u32, Results) = msg
        .body()
        .deserialize()
        .map_err(|e| format!("{method}: bad response: {e}"))?;
    match code {
        0 => Ok(results),
        1 => Err(format!("{method}: cancelled by the user")),
        _ => Err(format!("{method}: the portal refused")),
    }
}

fn portal_error(e: &zbus::Error) -> String {
    match e {
        zbus::Error::MethodError(name, text, _) => {
            format!("{} ({name})", text.clone().unwrap_or_default())
        }
        other => other.to_string(),
    }
}

fn string_of(results: &Results, key: &str) -> Option<String> {
    results
        .get(key)
        .and_then(|v| String::try_from(v.clone()).ok())
}

/// A screen share granted by the portal: a PipeWire stream to read.
pub struct ScreenCast {
    conn: Connection,
    pub session: OwnedObjectPath,
    /// The PipeWire node of the stream.
    pub node: u32,
    /// Its size in pixels, when the portal says.
    pub size: Option<(i32, i32)>,
    /// Closed by us: the watch ends without telling.
    closed: Arc<AtomicBool>,
}

impl ScreenCast {
    /// Asks for a monitor or window to record. With a restore token from an
    /// earlier run (at `token`), the picker is skipped; the new token is saved
    /// there.
    pub fn open(conn: &Connection, token: &Path) -> Result<Self, String> {
        let proxy = Proxy::new(conn, DESTINATION, PATH, SCREEN_CAST).map_err(|e| e.to_string())?;
        let version: u32 = proxy.get_property("version").map_err(|_| {
            "The ScreenCast portal is missing: install xdg-desktop-portal and your desktop's \
             backend (xdg-desktop-portal-gnome, -kde, -wlr, ...)"
                .to_owned()
        })?;
        let available: u32 = proxy
            .get_property("AvailableSourceTypes")
            .unwrap_or(MONITOR);
        let session_token = next_token();
        let mut options = HashMap::new();
        options.insert("session_handle_token", Value::from(session_token.as_str()));
        let results = request(conn, SCREEN_CAST, "CreateSession", options, |p, o| {
            p.call_method("CreateSession", &(o,))
        })?;
        let session = string_of(&results, "session_handle").ok_or("CreateSession: no session")?;
        let session = OwnedObjectPath::try_from(session).map_err(|e| e.to_string())?;

        let mut options = HashMap::new();
        options.insert("types", Value::from(available & (MONITOR | WINDOW)));
        options.insert("multiple", Value::from(false));
        options.insert("cursor_mode", Value::from(CURSOR_HIDDEN));
        let saved = std::fs::read_to_string(token)
            .ok()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty());
        if version >= 4 {
            options.insert("persist_mode", Value::from(PERSIST_UNTIL_REVOKED));
            if let Some(t) = &saved {
                options.insert("restore_token", Value::from(t.as_str()));
            }
        }
        request(conn, SCREEN_CAST, "SelectSources", options, |p, o| {
            p.call_method("SelectSources", &(session.as_ref(), o))
        })?;
        let results = request(conn, SCREEN_CAST, "Start", HashMap::new(), |p, o| {
            p.call_method("Start", &(session.as_ref(), "", o))
        })?;
        if let Some(t) = string_of(&results, "restore_token") {
            if let Some(dir) = token.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(token, t);
        }
        let streams = results.get("streams").ok_or("Start: no streams")?.clone();
        let (node, size) = first_stream(streams).ok_or("Start: no stream")?;
        Ok(Self {
            conn: conn.clone(),
            session,
            node,
            size,
            closed: Arc::default(),
        })
    }

    /// A PipeWire connection that may read the stream: a fresh one per reader,
    /// as a connection serves one client.
    pub fn remote(&self) -> Result<OwnedFd, String> {
        let proxy =
            Proxy::new(&self.conn, DESTINATION, PATH, SCREEN_CAST).map_err(|e| e.to_string())?;
        let remote: zbus::zvariant::OwnedFd = proxy
            .call_method(
                "OpenPipeWireRemote",
                &(self.session.as_ref(), HashMap::<&str, Value<'_>>::new()),
            )
            .and_then(|m| m.body().deserialize())
            .map_err(|e| format!("OpenPipeWireRemote: {}", portal_error(&e)))?;
        Ok(OwnedFd::from(remote))
    }

    /// Waits (in a thread) for the compositor to end the share; then `closed`
    /// runs.
    pub fn watch(&self, closed: impl FnOnce() + Send + 'static) {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .interface(SESSION)
            .and_then(|b| b.member("Closed"))
            .and_then(|b| b.path(self.session.as_ref()))
            .map(|b| b.build());
        let Ok(rule) = rule else {
            return;
        };
        let Ok(mut messages) = MessageIterator::for_match_rule(rule, &self.conn, None) else {
            return;
        };
        let ours = self.closed.clone();
        let _ = std::thread::Builder::new()
            .name("screencast-watch".into())
            .spawn(move || {
                if let Some(Ok(_)) = messages.next() {
                    if !ours.load(Ordering::Relaxed) {
                        closed();
                    }
                }
            });
    }

    pub fn close(&self) {
        if let Ok(proxy) = Proxy::new(&self.conn, DESTINATION, self.session.as_ref(), SESSION) {
            let _ = proxy.call_noreply("Close", &());
        }
        // The portal says nothing when we close: the watch is woken by a
        // `Closed` of our own, to us only.
        self.closed.store(true, Ordering::Relaxed);
        if let Some(me) = self.conn.unique_name() {
            let _ = self.conn.emit_signal(
                Some(me.to_owned()),
                self.session.as_ref(),
                SESSION,
                "Closed",
                &HashMap::<&str, Value<'_>>::new(),
            );
        }
    }
}

/// The node and size of the first stream of a `Start` result.
fn first_stream(streams: OwnedValue) -> Option<(u32, Option<(i32, i32)>)> {
    let streams: Vec<Value<'_>> = Vec::try_from(streams).ok()?;
    let first = streams.into_iter().next()?;
    let fields: zbus::zvariant::Structure<'_> = first.downcast().ok()?;
    let fields = fields.fields();
    let node: u32 = fields.first()?.downcast_ref().ok()?;
    let props: HashMap<String, OwnedValue> = fields
        .get(1)
        .and_then(|v| v.try_to_owned().ok())
        .and_then(|v| HashMap::try_from(v).ok())
        .unwrap_or_default();
    let size = props
        .get("size")
        .and_then(|v| <(i32, i32)>::try_from(v.clone()).ok());
    Some((node, size))
}

/// What the GlobalShortcuts portal knows a shortcut as.
pub const SAVE_ID: &str = "save-replay";
pub const BOOKMARK_ID: &str = "bookmark";

/// Hotkeys through the GlobalShortcuts portal.
pub struct Shortcuts {
    conn: Connection,
    session: OwnedObjectPath,
}

impl Shortcuts {
    /// Binds the save (and bookmark) shortcuts; `triggers` are the preferred
    /// keys in the portal's spelling (`CTRL+ALT+F10`). Returns what the desktop
    /// bound them to, by id.
    pub fn bind(
        conn: &Connection,
        triggers: &[(&str, &str, &str)],
    ) -> Result<(Self, Vec<(String, String)>), String> {
        let proxy = Proxy::new(conn, DESTINATION, PATH, SHORTCUTS).map_err(|e| e.to_string())?;
        let _: u32 = proxy.get_property("version").map_err(|_| {
            "Hotkeys on Wayland need the GlobalShortcuts portal (KDE Plasma, GNOME 48 or \
             newer); this desktop has none. Replays can still be saved from the app or the tray."
                .to_owned()
        })?;
        let session_token = next_token();
        let mut options = HashMap::new();
        options.insert("session_handle_token", Value::from(session_token.as_str()));
        let results = request(conn, SHORTCUTS, "CreateSession", options, |p, o| {
            p.call_method("CreateSession", &(o,))
        })?;
        let session = string_of(&results, "session_handle").ok_or("CreateSession: no session")?;
        let session = OwnedObjectPath::try_from(session).map_err(|e| e.to_string())?;
        let list: Vec<(&str, HashMap<&str, Value<'_>>)> = triggers
            .iter()
            .map(|(id, description, trigger)| {
                let mut o = HashMap::new();
                o.insert("description", Value::from(*description));
                o.insert("preferred_trigger", Value::from(*trigger));
                (*id, o)
            })
            .collect();
        let results = request(conn, SHORTCUTS, "BindShortcuts", HashMap::new(), |p, o| {
            p.call_method("BindShortcuts", &(session.as_ref(), &list, "", o))
        })?;
        let bound = results
            .get("shortcuts")
            .cloned()
            .map(bound_shortcuts)
            .unwrap_or_default();
        Ok((
            Self {
                conn: conn.clone(),
                session,
            },
            bound,
        ))
    }

    /// Delivers activations (by shortcut id) to `activated`, from a thread.
    pub fn watch(&self, activated: impl Fn(String) + Send + 'static) {
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .interface(SHORTCUTS)
            .and_then(|b| b.member("Activated"))
            .map(|b| b.build());
        let Ok(rule) = rule else {
            return;
        };
        let Ok(messages) = MessageIterator::for_match_rule(rule, &self.conn, None) else {
            return;
        };
        let session = self.session.clone();
        let _ = std::thread::Builder::new()
            .name("shortcuts-watch".into())
            .spawn(move || {
                for msg in messages.flatten() {
                    let body: Result<(OwnedObjectPath, String, u64, Results), _> =
                        msg.body().deserialize();
                    if let Ok((s, id, _, _)) = body {
                        if s == session {
                            activated(id);
                        }
                    }
                }
            });
    }
}

impl Drop for Shortcuts {
    fn drop(&mut self) {
        if let Ok(proxy) = Proxy::new(&self.conn, DESTINATION, self.session.as_ref(), SESSION) {
            let _ = proxy.call_noreply("Close", &());
        }
    }
}

/// `(id, trigger description)` of each bound shortcut.
fn bound_shortcuts(list: OwnedValue) -> Vec<(String, String)> {
    let Ok(items) = Vec::<Value<'_>>::try_from(list) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| {
            let s: zbus::zvariant::Structure<'_> = item.downcast().ok()?;
            let f = s.fields();
            let id: String = f.first()?.downcast_ref().ok()?;
            let props: HashMap<String, OwnedValue> =
                HashMap::try_from(f.get(1)?.try_to_owned().ok()?).ok()?;
            let desc = props
                .get("trigger_description")
                .and_then(|v| String::try_from(v.clone()).ok())
                .unwrap_or_default();
            Some((id, desc))
        })
        .collect()
}

/// A hotkey in the shortcuts specification's spelling: `CTRL+ALT+F10`,
/// `SHIFT+r`.
pub fn trigger_of(key: &super::super::Hotkey) -> Option<String> {
    let mut parts = Vec::new();
    for (on, name) in [
        (key.ctrl, "CTRL"),
        (key.alt, "ALT"),
        (key.shift, "SHIFT"),
        (key.win, "LOGO"),
    ] {
        if on {
            parts.push(name.to_owned());
        }
    }
    let name = match key.vk {
        0x30..=0x39 | 0x41..=0x5A => char::from(key.vk as u8).to_ascii_lowercase().to_string(),
        0x70..=0x87 => format!("F{}", key.vk - 0x70 + 1),
        _ => return None,
    };
    parts.push(name);
    Some(parts.join("+"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::Hotkey;

    #[test]
    fn triggers() {
        let t = |s: &str| trigger_of(&Hotkey::parse(s).unwrap());
        assert_eq!(t("Alt+F10").as_deref(), Some("ALT+F10"));
        assert_eq!(t("Ctrl+Shift+R").as_deref(), Some("CTRL+SHIFT+r"));
        assert_eq!(t("Win+7").as_deref(), Some("LOGO+7"));
    }

    #[test]
    fn token_lives_next_to_the_buffer() {
        assert_eq!(
            token_path(Path::new("/tmp/cache/replay")),
            PathBuf::from("/tmp/cache/screencast-restore.token")
        );
    }
}
