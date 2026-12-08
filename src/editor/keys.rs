//! The editor's keyboard map.

use egui::{Key, Modifiers};

/// Something a key asks the editor to do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Command {
    TogglePause,
    /// Seek by this many seconds.
    Step(f64),
    /// One frame forward (`true`) or back; pauses.
    Frame(bool),
    SetIn,
    SetOut,
    /// To the next bookmark (`true`) or the previous one.
    Bookmark(bool),
    Save,
    Close,
}

/// Seconds per arrow key press, and with Shift.
pub const STEP: f64 = 1.0;
pub const BIG_STEP: f64 = 5.0;

/// The command for a key press, if any. Keys with Ctrl, Alt or the command key
/// are left alone.
pub fn command_for(key: Key, mods: Modifiers) -> Option<Command> {
    if mods.ctrl || mods.alt || mods.mac_cmd || mods.command {
        return None;
    }
    let step = if mods.shift { BIG_STEP } else { STEP };
    Some(match key {
        Key::Space => Command::TogglePause,
        Key::ArrowLeft => Command::Step(-step),
        Key::ArrowRight => Command::Step(step),
        Key::Comma if !mods.shift => Command::Frame(false),
        Key::Period if !mods.shift => Command::Frame(true),
        Key::I if !mods.shift => Command::SetIn,
        Key::O if !mods.shift => Command::SetOut,
        Key::M => Command::Bookmark(!mods.shift),
        Key::Enter if !mods.shift => Command::Save,
        Key::Escape => Command::Close,
        _ => return None,
    })
}

/// Removes the key presses the editor handles from `events` and returns their
/// commands in order. Key repeats count (holding an arrow keeps seeking).
pub fn take_commands(events: &mut Vec<egui::Event>) -> Vec<Command> {
    let mut out = Vec::new();
    events.retain(|e| match e {
        egui::Event::Key {
            key,
            pressed,
            modifiers,
            ..
        } => match command_for(*key, *modifiers) {
            Some(cmd) => {
                if *pressed {
                    out.push(cmd);
                }
                false
            }
            None => true,
        },
        // Space also arrives as text; it must not reach a focused widget.
        egui::Event::Text(t) => t != " ",
        _ => true,
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: Key, modifiers: Modifiers, pressed: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn map() {
        let none = Modifiers::NONE;
        assert_eq!(command_for(Key::Space, none), Some(Command::TogglePause));
        assert_eq!(command_for(Key::ArrowLeft, none), Some(Command::Step(-1.0)));
        assert_eq!(
            command_for(Key::ArrowRight, Modifiers::SHIFT),
            Some(Command::Step(5.0))
        );
        assert_eq!(command_for(Key::Comma, none), Some(Command::Frame(false)));
        assert_eq!(command_for(Key::Period, none), Some(Command::Frame(true)));
        assert_eq!(command_for(Key::I, none), Some(Command::SetIn));
        assert_eq!(command_for(Key::O, none), Some(Command::SetOut));
        assert_eq!(command_for(Key::M, none), Some(Command::Bookmark(true)));
        assert_eq!(
            command_for(Key::M, Modifiers::SHIFT),
            Some(Command::Bookmark(false))
        );
        assert_eq!(command_for(Key::Enter, none), Some(Command::Save));
        assert_eq!(command_for(Key::Escape, none), Some(Command::Close));
        assert_eq!(command_for(Key::A, none), None);
        // Shortcuts with Ctrl or Alt are not the editor's.
        assert_eq!(command_for(Key::I, Modifiers::CTRL), None);
        assert_eq!(command_for(Key::Enter, Modifiers::ALT), None);
        assert_eq!(command_for(Key::I, Modifiers::SHIFT), None);
    }

    #[test]
    fn takes_only_editor_keys() {
        let mut events = vec![
            key(Key::I, Modifiers::NONE, true),
            key(Key::I, Modifiers::NONE, false),
            egui::Event::Text(" ".into()),
            egui::Event::Text("x".into()),
            key(Key::A, Modifiers::NONE, true),
            key(Key::ArrowRight, Modifiers::SHIFT, true),
        ];
        let cmds = take_commands(&mut events);
        assert_eq!(cmds, [Command::SetIn, Command::Step(5.0)]);
        assert_eq!(
            events,
            [
                egui::Event::Text("x".into()),
                key(Key::A, Modifiers::NONE, true)
            ]
        );
    }
}
