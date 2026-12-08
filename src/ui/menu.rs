//! Task 6: context menu.

use super::UiAction;
use crate::model::Clip;

#[cfg(windows)]
const TRASH_LABEL: &str = "Move to Recycle Bin";
#[cfg(not(windows))]
const TRASH_LABEL: &str = "Move to trash";

/// Fills a context menu for `clip`, or for `targets` when several clips are
/// selected (call inside `Response::context_menu`). `starred`: all targets are.
pub fn clip_menu(
    ui: &mut egui::Ui,
    clip: &Clip,
    targets: &[u32],
    starred: bool,
    actions: &mut Vec<UiAction>,
) {
    let id = clip.id;
    let star = if starred {
        (
            "Remove star".to_owned(),
            UiAction::Star(targets.to_vec(), false),
        )
    } else {
        ("Star".to_owned(), UiAction::Star(targets.to_vec(), true))
    };
    let items: Vec<(String, UiAction)> = if targets.len() > 1 {
        let n = targets.len();
        vec![
            star,
            ("Copy".into(), UiAction::CopyFile(targets.to_vec())),
            ("Copy paths".into(), UiAction::CopyPath(targets.to_vec())),
            (
                format!("{TRASH_LABEL} ({n} clips)"),
                UiAction::Trash(targets.to_vec()),
            ),
        ]
    } else {
        vec![
            ("Edit".into(), UiAction::Edit(id)),
            ("Open in mpv".into(), UiAction::Open(id)),
            ("Show in folder".into(), UiAction::Reveal(id)),
            star,
            ("Copy".into(), UiAction::CopyFile(vec![id])),
            ("Copy path".into(), UiAction::CopyPath(vec![id])),
            ("Rename".into(), UiAction::BeginRename(id)),
            (TRASH_LABEL.into(), UiAction::Trash(vec![id])),
        ]
    };
    if targets.len() > 1 {
        ui.weak(format!("{} clips selected", targets.len()));
        ui.separator();
    }
    for (label, action) in items {
        // After Copy path: sharing.
        let share = targets.len() <= 1 && label == "Copy path";
        if ui.button(label).clicked() {
            actions.push(action);
            ui.close();
        }
        if share {
            ui.menu_button("Export for Discord", |ui| {
                for (size, bytes) in crate::export::LIMITS {
                    if ui.button(size).clicked() {
                        actions.push(UiAction::ExportDiscord(id, bytes));
                        ui.close();
                    }
                }
            });
        }
    }
}
