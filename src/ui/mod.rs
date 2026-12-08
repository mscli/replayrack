//! UI components. They read the index and return actions; they never do I/O.

pub mod grid;
pub mod header;
pub mod keys;
pub mod menu;
pub mod native;
pub mod preview;
pub mod search;

use std::sync::Arc;

/// A filtered and sorted view of the index: positions into `Index::clips`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct View {
    pub groups: Vec<GroupView>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupView {
    pub name: Arc<str>,
    /// Positions into `Index::clips`, in display order.
    pub items: Vec<usize>,
}

/// Something the user asked for. `App` performs it (off the UI thread where needed).
#[derive(Debug, Clone, PartialEq)]
pub enum UiAction {
    /// Open in the external mpv.
    Open(u32),
    /// Open in the built-in editor.
    Edit(u32),
    Reveal(u32),
    /// Copy the files, to paste into a chat or a folder (Ctrl+C).
    CopyFile(Vec<u32>),
    /// Copy the paths, one per line.
    CopyPath(Vec<u32>),
    /// Re-encode to fit a Discord upload limit (bytes), then copy the result.
    ExportDiscord(u32, u64),
    /// Start inline rename (F2).
    BeginRename(u32),
    Rename {
        id: u32,
        new_name: String,
    },
    Trash(Vec<u32>),
    /// Star (`true`) or unstar the clips.
    Star(Vec<u32>, bool),
    ToggleGroup(Arc<str>),
    /// Clips currently on screen, for thumbnail priority.
    Visible(Vec<u32>),
    FocusSearch,
    ChangeFolder,
}

/// Selection and navigation state shared by grid and keys.
#[derive(Debug, Default, Clone)]
pub struct UiState {
    /// The focused clip: the one last clicked or reached with the arrow keys.
    pub selected: Option<u32>,
    /// All selected clips when more than the focused one is (Ctrl or Shift click),
    /// in screen order; empty otherwise.
    pub picked: Vec<u32>,
    /// Where a Shift-click range starts.
    pub anchor: Option<u32>,
    pub query: String,
    pub renaming: Option<(u32, String)>,
    /// Grid columns in the last frame, for arrow-key navigation.
    pub columns: usize,
    /// Starred clips, refreshed with the view.
    pub starred: std::collections::HashSet<u32>,
}

impl UiState {
    /// Selects only `id`.
    pub fn select(&mut self, id: u32) {
        self.selected = Some(id);
        self.anchor = Some(id);
        self.picked.clear();
    }

    pub fn clear_selection(&mut self) {
        self.selected = None;
        self.anchor = None;
        self.picked.clear();
    }

    /// Ctrl-click: adds `id` to the selection or removes it.
    pub fn toggle(&mut self, id: u32) {
        if self.picked.is_empty() {
            self.picked.extend(self.selected);
        }
        match self.picked.iter().position(|&p| p == id) {
            Some(i) => {
                self.picked.remove(i);
            }
            None => self.picked.push(id),
        }
        self.selected = Some(id);
        self.anchor = Some(id);
    }

    /// Shift-click: selects the clips from the anchor to `id`, in `order` (the
    /// clips on screen, top to bottom).
    pub fn extend_to(&mut self, id: u32, order: &[u32]) {
        let from = self.anchor.or(self.selected).unwrap_or(id);
        let (Some(a), Some(b)) = (
            order.iter().position(|&c| c == from),
            order.iter().position(|&c| c == id),
        ) else {
            self.select(id);
            return;
        };
        self.picked = order[a.min(b)..=a.max(b)].to_vec();
        self.selected = Some(id);
        self.anchor = Some(from);
    }

    /// Selects every clip in `order`.
    pub fn select_all(&mut self, order: &[u32]) {
        if order.is_empty() {
            return;
        }
        if !self.selected.is_some_and(|s| order.contains(&s)) {
            self.selected = order.first().copied();
        }
        self.anchor = self.selected;
        self.picked = order.to_vec();
    }

    pub fn is_selected(&self, id: u32) -> bool {
        if self.picked.is_empty() {
            self.selected == Some(id)
        } else {
            self.picked.contains(&id)
        }
    }

    /// The clips an action on the selection applies to.
    pub fn targets(&self) -> Vec<u32> {
        if self.picked.is_empty() {
            self.selected.into_iter().collect()
        } else {
            self.picked.clone()
        }
    }
}

/// The ids of the clips on screen, top to bottom (collapsed groups left out).
pub fn screen_order(
    view: &View,
    index: &crate::library::Index,
    collapsed: &std::collections::HashSet<Arc<str>>,
) -> Vec<u32> {
    view.groups
        .iter()
        .filter(|g| !collapsed.contains(&g.name))
        .flat_map(|g| {
            g.items
                .iter()
                .filter_map(|&p| index.clips.get(p).map(|c| c.id))
        })
        .collect()
}

#[cfg(test)]
mod selection_tests {
    use super::UiState;

    #[test]
    fn click_ctrl_and_shift() {
        let order = [1, 2, 3, 4, 5];
        let mut s = UiState::default();
        s.select(2);
        assert_eq!(s.targets(), [2]);
        s.extend_to(4, &order);
        assert_eq!(s.targets(), [2, 3, 4]);
        // A second Shift-click keeps the anchor.
        s.extend_to(1, &order);
        assert_eq!(s.targets(), [1, 2]);
        s.toggle(5);
        assert_eq!(s.targets(), [1, 2, 5]);
        s.toggle(1);
        assert_eq!(s.targets(), [2, 5]);
        assert!(s.is_selected(5) && !s.is_selected(1));
        s.select(3);
        assert_eq!(s.targets(), [3]);
        s.select_all(&order);
        assert_eq!(s.targets(), order);
        assert_eq!(s.selected, Some(3));
        s.clear_selection();
        assert!(s.targets().is_empty());
    }

    #[test]
    fn ctrl_click_from_a_single_selection_keeps_it() {
        let mut s = UiState::default();
        s.select(7);
        s.toggle(9);
        assert_eq!(s.targets(), [7, 9]);
        // Shift-click on something not on screen falls back to a single selection.
        s.extend_to(42, &[7, 9]);
        assert_eq!(s.targets(), [42]);
    }
}
